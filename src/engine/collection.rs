use std::collections::{ HashMap, HashSet };

use super::compound::{ Compound, Keys, Probe };
use super::index::{ Found, Index, key_values };
use crate::error::Error;
use crate::document::document::Document;
use crate::document::fields::Name;
use crate::document::object_id::ObjectId;
use crate::document::value::Value;
use crate::query::filter::{ Filter, is_operator_doc };
use crate::query::find::{ Direction, FindOptions, arrange };
use crate::query::update::{ apply_validated, validate_update };

const NAMES_MAX: usize = 10_000;

const PROBE: usize = 4096;

const SHRINK_ABOVE: usize = 1024;

#[derive(Clone)]
pub struct Collection {
    docs: HashMap<ObjectId, Document>,
    indexes: HashMap<String, Index>,
    compounds: Vec<Compound>,
    guarded: bool,
    names: HashSet<Name>,
    version: u64,
}

impl Collection {
    pub fn new() -> Self {
        Collection {
            docs: HashMap::new(),
            indexes: HashMap::new(),
            compounds: Vec::new(),
            guarded: false,
            names: HashSet::new(),
            version: 0,
        }
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn stamp(&mut self, version: u64) {
        self.version = version;
    }

    pub fn insert(&mut self, doc: Document) -> Result<ObjectId, Error> {
        self.insert_with(doc, true)
    }

    pub fn replay_insert(&mut self, doc: Document) -> Result<ObjectId, Error> {
        self.insert_with(doc, false)
    }

    fn insert_with(&mut self, mut doc: Document, enforce: bool) -> Result<ObjectId, Error> {
        doc.ensure_id();

        let id = match doc.fields.get("_id") {
            Some(Value::ObjectId(id)) => *id,
            _ => {
                return Err(Error::invalid("_id must be an ObjectId"));
            }
        };

        if self.docs.contains_key(&id) {
            return Err(Error::duplicate("duplicate _id"));
        }

        doc.fields.share_names(&mut self.names, NAMES_MAX);
        let keys = if self.guarded { self.check_insert(&id, &doc, enforce)? } else { Vec::new() };
        for index in self.indexes.values_mut() {
            index.add(id, &doc);
        }
        for (compound, keys) in self.compounds.iter_mut().zip(keys) {
            compound.add(id, keys);
        }
        self.docs.insert(id, doc);
        Ok(id)
    }

    fn check_insert(
        &self,
        id: &ObjectId,
        doc: &Document,
        enforce: bool
    ) -> Result<Vec<Keys>, Error> {
        if enforce {
            self.check_unique_fields(id, doc)?;
        }
        let mut all = Vec::with_capacity(self.compounds.len());
        for compound in &self.compounds {
            let keys = match compound.keys(doc) {
                Ok(keys) => keys,
                Err(e) if enforce => {
                    return Err(e);
                }
                Err(_) => Keys::default(),
            };
            if enforce && compound.unique() && compound.clash(id, &keys) {
                return Err(duplicate_key(compound.fields()));
            }
            all.push(keys);
        }
        Ok(all)
    }

    fn check_unique_fields(&self, id: &ObjectId, doc: &Document) -> Result<(), Error> {
        for index in self.indexes.values() {
            if index.unique && self.clashes(index, id, doc) {
                return Err(duplicate_key(&[index.field().to_string()]));
            }
        }
        Ok(())
    }

    fn check_unique(&self, id: &ObjectId, doc: &Document) -> Result<(), Error> {
        self.check_unique_fields(id, doc)?;
        for compound in &self.compounds {
            let keys = compound.keys(doc)?;
            if compound.unique() && compound.clash(id, &keys) {
                return Err(duplicate_key(compound.fields()));
            }
        }
        Ok(())
    }

    // the index only says who may share a key, so their keys are compared
    fn clashes(&self, index: &Index, id: &ObjectId, doc: &Document) -> bool {
        let field = index.field();
        let (keys, _) = key_values(doc, field);
        let shares = |other: &Document| {
            let (theirs, _) = key_values(other, field);
            keys.iter().any(|key| theirs.iter().any(|their| their.equals(key)))
        };
        keys.iter().any(|key| {
            match index.holders(key) {
                Some(ids) => {
                    ids.iter()
                        .filter(|other| *other != id)
                        .any(|other| self.docs.get(other).is_some_and(&shares))
                }
                None => self.docs.iter().any(|(other, doc)| other != id && shares(doc)),
            }
        })
    }

    pub fn get(&self, id: &ObjectId) -> Option<&Document> {
        self.docs.get(id)
    }

    pub fn delete(&mut self, id: &ObjectId) -> Option<Document> {
        let doc = self.docs.remove(id)?;
        for index in self.indexes.values_mut() {
            index.remove(id, &doc);
        }
        for compound in &mut self.compounds {
            if let Ok(keys) = compound.keys(&doc) {
                compound.remove(id, &keys);
            }
        }
        self.shrink();
        Some(doc)
    }

    fn shrink(&mut self) {
        let room = self.docs.capacity();
        if room > SHRINK_ABOVE && self.docs.len() < room / 4 {
            self.docs.shrink_to_fit();
            for index in self.indexes.values_mut() {
                index.shrink();
            }
        }
    }

    pub fn len(&self) -> usize {
        self.docs.len()
    }

    pub fn docs(&self) -> impl Iterator<Item = &Document> {
        self.docs.values()
    }

    pub fn index_fields(&self) -> impl Iterator<Item = &str> {
        self.indexes.keys().map(|field| field.as_str())
    }

    pub fn index_count(&self) -> usize {
        self.indexes.len() + self.compounds.len()
    }

    pub fn index_specs(&self) -> Vec<(Vec<String>, bool)> {
        let single = self.indexes
            .values()
            .map(|index| (vec![index.field().to_string()], index.unique));
        let compound = self.compounds.iter().map(|c| (c.fields().to_vec(), c.unique()));
        let mut specs: Vec<_> = single.chain(compound).collect();
        specs.sort();
        specs
    }

    pub fn create_index(&mut self, fields: &[String], unique: bool) -> Result<bool, Error> {
        self.create_index_with(fields, unique, true)
    }

    pub fn replay_create_index(&mut self, fields: &[String], unique: bool) -> Result<bool, Error> {
        self.create_index_with(fields, unique, false)
    }

    fn create_index_with(
        &mut self,
        fields: &[String],
        unique: bool,
        enforce: bool
    ) -> Result<bool, Error> {
        let existing = match fields {
            [field] => self.indexes.get(field).map(|index| index.unique),
            _ =>
                self.compounds
                    .iter()
                    .find(|c| c.fields() == fields)
                    .map(|c| c.unique()),
        };
        match existing {
            Some(same) if same == unique => {
                return Ok(false);
            }
            Some(_) => {
                return Err(
                    Error::invalid(
                        format!(
                            "an index on {} exists with another unique setting",
                            fields.join(", ")
                        )
                    )
                );
            }
            None => {}
        }

        if let [field] = fields {
            let mut index = Index::new(field);
            index.unique = unique;
            for (id, doc) in &self.docs {
                if unique && enforce && self.clashes(&index, id, doc) {
                    return Err(duplicate_key(fields));
                }
                index.add(*id, doc);
            }
            self.indexes.insert(field.clone(), index);
        } else {
            let mut compound = Compound::new(fields.to_vec(), unique);
            for (id, doc) in &self.docs {
                let keys = match compound.keys(doc) {
                    Ok(keys) => keys,
                    Err(e) if enforce => {
                        return Err(e);
                    }
                    Err(_) => Keys::default(),
                };
                if unique && enforce && compound.clash(id, &keys) {
                    return Err(duplicate_key(fields));
                }
                compound.add(*id, keys);
            }
            self.compounds.push(compound);
        }
        self.guard();
        Ok(true)
    }

    fn guard(&mut self) {
        self.guarded = !self.compounds.is_empty() || self.indexes.values().any(|i| i.unique);
    }

    pub fn drop_index(&mut self, fields: &[String]) -> bool {
        let dropped = match fields {
            [field] => self.indexes.remove(field).is_some(),
            _ => {
                let before = self.compounds.len();
                self.compounds.retain(|c| c.fields() != fields);
                self.compounds.len() < before
            }
        };
        self.guard();
        dropped
    }

    #[cfg(test)]
    pub fn has_index(&self, field: &str) -> bool {
        self.indexes.contains_key(field)
    }

    pub fn find(&self, filter: &Document, options: &FindOptions) -> Result<Vec<&Document>, Error> {
        let compiled = Filter::compile(filter)?;
        let plan = self.plan(filter);
        if let Some(found) = self.walk_index(&compiled, options, plan.as_ref())? {
            return Ok(found);
        }
        if let Some(found) = self.walk_compound(&compiled, filter, options, plan.as_ref()) {
            return Ok(found);
        }

        let found = self.collect_matches(&compiled, plan.as_ref(), options.needed());
        Ok(arrange(found?, options))
    }

    // walking reads about needed * docs / candidates documents, sorting reads all the candidates
    fn walk_index(
        &self,
        filter: &Filter,
        options: &FindOptions,
        plan: Option<&Plan>
    ) -> Result<Option<Vec<&Document>>, Error> {
        let ([(field, direction)], Some(limit)) = (options.sort.as_slice(), options.limit) else {
            return Ok(None);
        };
        let Some(index) = self.indexes.get(field) else {
            return Ok(None);
        };
        if !index.can_walk_in_order() {
            return Ok(None);
        }
        let candidates = plan.and_then(|plan| self.plan_size(plan));
        let needed = options.skip.saturating_add(limit);
        if
            candidates.is_some_and(
                |n| n.saturating_mul(n) <= needed.saturating_mul(self.docs.len())
            )
        {
            return Ok(None);
        }

        if limit == 0 {
            return Ok(Some(Vec::new()));
        }
        let mut skip = options.skip;
        let mut found = Vec::new();
        index.in_order(
            &self.docs,
            *direction == Direction::Descending,
            &mut (|id| {
                let Some(doc) = self.docs.get(id) else {
                    return Ok(true);
                };
                if !filter.matches(doc) {
                    return Ok(true);
                }
                if skip > 0 {
                    skip -= 1;
                    return Ok(true);
                }
                found.push(doc);
                Ok(found.len() < limit)
            })
        )?;
        Ok(Some(found))
    }

    fn walk_compound(
        &self,
        filter: &Filter,
        source: &Document,
        options: &FindOptions,
        plan: Option<&Plan>
    ) -> Option<Vec<&Document>> {
        let limit = options.limit?;
        for compound in self.compounds.iter().filter(|c| c.can_walk_in_order()) {
            let probe = compound.probe(source);
            let Some(descending) = compound.sorts_as(&probe, &options.sort) else {
                continue;
            };
            let needed = options.skip.saturating_add(limit);
            let reached = compound.count(&probe, PROBE);
            let candidates = plan
                .and_then(|plan| self.plan_size(plan))
                .map_or(reached, |n| n.min(reached));
            if candidates.saturating_mul(candidates) <= needed.saturating_mul(self.docs.len()) {
                return None;
            }

            let mut skip = options.skip;
            let mut found = Vec::new();
            if limit > 0 {
                compound.in_order(
                    &probe,
                    descending,
                    &mut (|id| {
                        let Some(doc) = self.docs.get(id) else {
                            return true;
                        };
                        if !filter.matches(doc) {
                            return true;
                        }
                        if skip > 0 {
                            skip -= 1;
                            return true;
                        }
                        found.push(doc);
                        found.len() < limit
                    })
                );
            }
            return Some(found);
        }
        None
    }

    pub fn count(&self, filter: &Document) -> Result<usize, Error> {
        if filter.fields.is_empty() {
            return Ok(self.docs.len());
        }
        let compiled = Filter::compile(filter)?;
        let plan = self.plan(filter);
        let mut count = 0;
        self.each_match(&compiled, plan.as_ref(), |_, _| {
            count += 1;
            true
        })?;
        Ok(count)
    }

    // all or nothing, no document changes if one fails
    pub fn update(
        &mut self,
        filter: &Document,
        update: &Document,
        limit: Option<usize>
    ) -> Result<Vec<ObjectId>, Error> {
        self.update_with(filter, update, limit, true)
    }

    pub fn replay_update(
        &mut self,
        filter: &Document,
        update: &Document,
        limit: Option<usize>
    ) -> Result<Vec<ObjectId>, Error> {
        self.update_with(filter, update, limit, false)
    }

    fn update_with(
        &mut self,
        filter: &Document,
        update: &Document,
        limit: Option<usize>,
        enforce: bool
    ) -> Result<Vec<ObjectId>, Error> {
        validate_update(update)?;
        let mut changed = Vec::new();
        for (id, doc) in self.matching(filter, limit)? {
            let mut new_doc = doc.clone();
            apply_validated(&mut new_doc, update, filter)?;
            changed.push((*id, new_doc));
        }

        let mut ids = Vec::with_capacity(changed.len());
        let mut done = Vec::new();
        for (id, mut new_doc) in changed {
            new_doc.fields.share_names(&mut self.names, NAMES_MAX);
            if self.guarded && enforce {
                if let Err(e) = self.check_unique(&id, &new_doc) {
                    self.undo(done);
                    return Err(e);
                }
            }
            if let Some(slot) = self.docs.get_mut(&id) {
                let old = std::mem::replace(slot, new_doc);
                for index in self.indexes.values_mut() {
                    index.update(&id, &old, slot);
                }
                for compound in &mut self.compounds {
                    compound.update(&id, &old, slot);
                }
                if self.guarded {
                    done.push((id, old));
                }
            }
            ids.push(id);
        }
        Ok(ids)
    }

    fn undo(&mut self, done: Vec<(ObjectId, Document)>) {
        for (id, old) in done.into_iter().rev() {
            if let Some(slot) = self.docs.get_mut(&id) {
                let new = std::mem::replace(slot, old);
                for index in self.indexes.values_mut() {
                    index.update(&id, &new, slot);
                }
                for compound in &mut self.compounds {
                    compound.update(&id, &new, slot);
                }
            }
        }
    }

    pub fn delete_many(
        &mut self,
        filter: &Document,
        limit: Option<usize>
    ) -> Result<Vec<ObjectId>, Error> {
        let ids: Vec<ObjectId> = self
            .matching(filter, limit)?
            .into_iter()
            .map(|(id, _)| *id)
            .collect();
        for id in &ids {
            self.delete(id);
        }
        Ok(ids)
    }

    pub fn first(
        &self,
        filter: &Document,
        options: &FindOptions
    ) -> Result<Option<ObjectId>, Error> {
        let found = self.find(filter, options)?;
        Ok(found.first().and_then(|doc| doc.id_field("_id").ok()))
    }

    // `doc` has to carry the id it replaces
    pub fn replace(&mut self, id: &ObjectId, doc: Document) -> Result<bool, Error> {
        self.replace_with(id, doc, true)
    }

    pub fn replay_replace(&mut self, id: &ObjectId, doc: Document) -> Result<bool, Error> {
        self.replace_with(id, doc, false)
    }

    fn replace_with(
        &mut self,
        id: &ObjectId,
        mut doc: Document,
        enforce: bool
    ) -> Result<bool, Error> {
        doc.fields.share_names(&mut self.names, NAMES_MAX);
        if self.guarded && enforce && self.docs.contains_key(id) {
            self.check_unique(id, &doc)?;
        }
        let Some(slot) = self.docs.get_mut(id) else {
            return Ok(false);
        };
        let old = std::mem::replace(slot, doc);
        for index in self.indexes.values_mut() {
            index.update(id, &old, slot);
        }
        for compound in &mut self.compounds {
            compound.update(id, &old, slot);
        }
        Ok(true)
    }

    pub fn distinct(&self, field: &str, filter: &Document) -> Result<Vec<Value>, Error> {
        let mut values: Vec<&Value> = Vec::new();
        for doc in self.find(filter, &FindOptions::default())? {
            for value in doc.resolve(field) {
                match value {
                    Value::Array(items) => values.extend(items),
                    _ => values.push(value),
                }
            }
        }
        values.sort_by(|a, b| a.sort_cmp(b));
        values.dedup_by(|a, b| a.equals(b));
        Ok(values.into_iter().cloned().collect())
    }

    pub fn holds_nothing(&self) -> bool {
        self.docs.is_empty() && self.indexes.is_empty() && self.compounds.is_empty()
    }

    fn matching(
        &self,
        filter: &Document,
        limit: Option<usize>
    ) -> Result<Vec<(&ObjectId, &Document)>, Error> {
        let compiled = Filter::compile(filter)?;
        let plan = self.plan(filter);
        self.collect_matches(&compiled, plan.as_ref(), limit)
    }

    fn collect_matches(
        &self,
        filter: &Filter,
        plan: Option<&Plan>,
        limit: Option<usize>
    ) -> Result<Vec<(&ObjectId, &Document)>, Error> {
        let max = limit.unwrap_or(usize::MAX);
        let mut found = Vec::new();
        if max > 0 {
            self.each_match(filter, plan, |id, doc| {
                found.push((id, doc));
                found.len() < max
            })?;
        }
        Ok(found)
    }

    fn each_match<'a>(
        &'a self,
        filter: &Filter,
        plan: Option<&Plan>,
        mut visit: impl FnMut(&'a ObjectId, &'a Document) -> bool
    ) -> Result<(), Error> {
        match plan.and_then(|plan| self.ids_for(plan)) {
            Some(ids) => {
                for id in ids {
                    if let Some((id, doc)) = self.docs.get_key_value(&id) {
                        if filter.matches(doc) && !visit(id, doc) {
                            break;
                        }
                    }
                }
            }
            None => {
                for (id, doc) in &self.docs {
                    if filter.matches(doc) && !visit(id, doc) {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn plan<'a>(&self, filter: &'a Document) -> Option<Plan<'a>> {
        let single = self.field_plan(filter);
        if self.compounds.is_empty() {
            return single;
        }

        // a compound index that fixes one condition finds what the index on that field finds, so it has to fix two
        let single_size = single.as_ref().map(|plan| self.plan_size(plan).unwrap_or(usize::MAX));
        let cap = single_size.map_or(PROBE, |size| size.min(PROBE));
        let mut best: Option<(Plan, usize, usize)> = None;
        for (index, compound) in self.compounds.iter().enumerate() {
            let probe = compound.probe(filter);
            if !probe.is_useful() || (single_size.is_some() && probe.covers() < 2) {
                continue;
            }
            let (size, covers) = (compound.count(&probe, cap), probe.covers());
            let better = match &best {
                Some((_, best_size, best_covers)) => {
                    size < *best_size || (size == *best_size && covers > *best_covers)
                }
                None => size < single_size.unwrap_or(usize::MAX),
            };
            if better {
                best = Some((Plan::Compound { index, probe }, size, covers));
            }
        }
        best.map(|(plan, _, _)| plan).or(single)
    }

    fn plan_size(&self, plan: &Plan) -> Option<usize> {
        match plan {
            Plan::Field { field, condition } => self.estimate(field, condition),
            Plan::Compound { index, probe } => Some(self.compounds[*index].count(probe, PROBE)),
        }
    }

    fn field_plan<'a>(&self, filter: &'a Document) -> Option<Plan<'a>> {
        let mut usable = filter.fields.iter().filter(|(name, _)| self.can_answer(name));
        let (field, condition) = usable.next()?;
        let Some(second) = usable.next() else {
            return Some(Plan::Field { field, condition });
        };

        let mut best = None;
        let mut best_size = usize::MAX;
        for (field, condition) in [(field, condition), second].into_iter().chain(usable) {
            if let Some(size) = self.estimate(field, condition) {
                if size < best_size {
                    best = Some(Plan::Field { field, condition });
                    best_size = size;
                }
            }
        }
        best
    }

    fn can_answer(&self, field: &str) -> bool {
        !field.starts_with('$') && (field == "_id" || self.indexes.contains_key(field))
    }

    fn estimate(&self, field: &str, condition: &Value) -> Option<usize> {
        if field == "_id" {
            match condition {
                Value::ObjectId(id) => {
                    return Some(self.docs.contains_key(id) as usize);
                }
                Value::Document(ops) if is_operator_doc(ops) => {
                    if let Some(Value::Array(values)) = ops.fields.get("$in") {
                        return Some(values.len());
                    }
                }
                _ => {}
            }
        }

        let index = self.indexes.get(field)?;
        // a missing field counts as null in a filter, and an index has nothing for those under null
        if matches!(condition, Value::Null) {
            return None;
        }
        match condition {
            Value::Document(ops) if is_operator_doc(ops) => {
                let Some(Value::Array(values)) = ops.fields.get("$in") else {
                    return index.range(ops).map(|ids| ids.take(PROBE).count());
                };
                values.iter().try_fold(0usize, |sum, value| {
                    if matches!(value, Value::Null) {
                        return None;
                    }
                    Some(sum + index.count_of(value)?)
                })
            }
            _ => index.count_of(condition),
        }
    }

    fn ids_for(&self, plan: &Plan) -> Option<Found<'_>> {
        let (field, condition) = match plan {
            Plan::Field { field, condition } => (*field, *condition),
            Plan::Compound { index, probe } => {
                return Some(self.compounds[*index].ids(probe));
            }
        };
        if field == "_id" {
            match condition {
                Value::ObjectId(id) => {
                    return Some(Box::new(self.docs.contains_key(id).then_some(*id).into_iter()));
                }
                Value::Document(ops) if is_operator_doc(ops) => {
                    if let Some(Value::Array(values)) = ops.fields.get("$in") {
                        let ids = values.iter().filter_map(|value| {
                            match value {
                                Value::ObjectId(id) if self.docs.contains_key(id) => Some(*id),
                                _ => None,
                            }
                        });
                        return Some(Box::new(ids.collect::<HashSet<_>>().into_iter()));
                    }
                }
                _ => {}
            }
        }

        let index = self.indexes.get(field)?;
        if matches!(condition, Value::Null) {
            return None;
        }
        match condition {
            Value::Document(ops) if is_operator_doc(ops) => {
                let Some(Value::Array(values)) = ops.fields.get("$in") else {
                    return index.range(ops);
                };
                if values.iter().any(|value| matches!(value, Value::Null)) {
                    return None;
                }
                if let [only] = values.as_slice() {
                    return index.lookup(only);
                }
                let mut ids = HashSet::new();
                for value in values {
                    ids.extend(index.lookup(value)?);
                }
                Some(Box::new(ids.into_iter()))
            }
            _ => index.lookup(condition),
        }
    }
}

enum Plan<'a> {
    Field {
        field: &'a str,
        condition: &'a Value,
    },
    Compound {
        index: usize,
        probe: Probe,
    },
}

fn duplicate_key(fields: &[String]) -> Error {
    Error::duplicate_key(format!("duplicate key in the unique index on {}", fields.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::find::Direction;

    impl Collection {
        fn index(&mut self, field: &str) -> bool {
            self.create_index(&[field.to_string()], false).unwrap()
        }

        fn candidates(&self, filter: &Document) -> Option<Found<'_>> {
            self.ids_for(&self.plan(filter)?)
        }

        fn find_in_index_order(
            &self,
            filter: &Document,
            options: &FindOptions
        ) -> Result<Option<Vec<&Document>>, Error> {
            let compiled = Filter::compile(filter)?;
            self.walk_index(&compiled, options, self.plan(filter).as_ref())
        }
    }

    fn plan_field<'a>(plan: &Plan<'a>) -> &'a str {
        match plan {
            Plan::Field { field, .. } => field,
            Plan::Compound { .. } => "compound",
        }
    }

    #[test]
    fn insert_then_get() {
        let mut c = Collection::new();
        let id = c.insert(Document::new()).unwrap();
        let doc = c.get(&id).unwrap();
        assert!(doc.fields.contains_key("_id"));
    }

    #[test]
    fn delete_removes() {
        let mut c = Collection::new();
        let id = c.insert(Document::new()).unwrap();
        assert!(c.delete(&id).is_some());
        assert!(c.get(&id).is_none());
    }

    #[test]
    fn insert_rejects_duplicate_id() {
        let mut c = Collection::new();
        let id = c.insert(Document::new()).unwrap();

        let mut copy = Document::new();
        copy.fields.insert(String::from("_id"), Value::ObjectId(id));
        assert!(c.insert(copy).is_err());
    }

    #[test]
    fn insert_rejects_non_object_id() {
        let mut c = Collection::new();
        let mut doc = Document::new();
        doc.fields.insert(String::from("_id"), Value::Int(1));
        assert!(c.insert(doc).is_err());
    }

    fn s(text: &str) -> Value {
        Value::String(text.to_string())
    }

    fn gt(n: i64) -> Value {
        Value::Document(Document::from_pairs(vec![("$gt", Value::Int(n))]))
    }

    fn inc_age() -> Document {
        let age = Document::from_pairs(vec![("age", Value::Int(1))]);
        Document::from_pairs(vec![("$inc", Value::Document(age))])
    }

    fn people() -> Collection {
        let mut c = Collection::new();
        c.insert(
            Document::from_pairs(vec![("name", s("Dylan")), ("age", Value::Int(25))])
        ).unwrap();
        c.insert(Document::from_pairs(vec![("name", s("Sam")), ("age", Value::Int(17))])).unwrap();
        c.insert(Document::from_pairs(vec![("name", s("Alex")), ("age", Value::Int(40))])).unwrap();
        c
    }

    #[test]
    fn find_by_equality() {
        let c = people();
        let filter = Document::from_pairs(vec![("name", s("Sam"))]);
        assert_eq!(c.find(&filter, &FindOptions::default()).unwrap().len(), 1);
    }

    #[test]
    fn find_with_operator() {
        let c = people();
        let filter = Document::from_pairs(vec![("age", gt(18))]);
        assert_eq!(c.find(&filter, &FindOptions::default()).unwrap().len(), 2);
    }

    #[test]
    fn find_with_empty_filter_returns_everything() {
        let c = people();
        assert_eq!(c.find(&Document::new(), &FindOptions::default()).unwrap().len(), 3);
    }

    #[test]
    fn find_with_bad_filter_is_an_error() {
        let c = people();
        let filter = Document::from_pairs(vec![("$nope", Value::Int(1))]);
        assert!(c.find(&filter, &FindOptions::default()).is_err());
    }

    #[test]
    fn update_changes_every_match() {
        let mut c = people();
        let filter = Document::from_pairs(vec![("age", gt(18))]);
        assert_eq!(c.update(&filter, &inc_age(), None).unwrap().len(), 2);

        let now_26 = Document::from_pairs(vec![("age", Value::Int(26))]);
        assert_eq!(c.find(&now_26, &FindOptions::default()).unwrap().len(), 1);
        let still_17 = Document::from_pairs(vec![("age", Value::Int(17))]);
        assert_eq!(c.find(&still_17, &FindOptions::default()).unwrap().len(), 1);
    }

    #[test]
    fn failed_update_changes_nothing() {
        let mut c = people();
        c.insert(Document::from_pairs(vec![("name", s("Robin")), ("age", s("unknown"))])).unwrap();

        assert!(c.update(&Document::new(), &inc_age(), None).is_err());
        let still_25 = Document::from_pairs(vec![("age", Value::Int(25))]);
        assert_eq!(c.find(&still_25, &FindOptions::default()).unwrap().len(), 1);
    }

    fn eq(field: &str, value: Value) -> Document {
        Document::from_pairs(vec![(field, value)])
    }

    fn ids(docs: Vec<&Document>) -> Vec<String> {
        let mut ids: Vec<String> = docs
            .iter()
            .map(|doc| doc.id_field("_id").unwrap().to_string())
            .collect();
        ids.sort();
        ids
    }

    #[test]
    fn index_gives_the_same_answers_as_a_scan() {
        let mut plain = Collection::new();
        let mut indexed = Collection::new();
        indexed.index("age");
        indexed.index("name");

        let ages = [
            Value::Int(10),
            Value::Float(10.0),
            Value::Int(20),
            Value::Null,
            Value::Bool(true),
            s("10"),
            Value::Array(vec![Value::Int(10)]),
            Value::Float(f64::NAN),
            Value::Float(-0.0),
            Value::Int(0),
            Value::Float(-7.5),
            Value::Int(9007199254740992),
            Value::Int(9007199254740993),
            s("apple"),
            s("banana"),
            s(""),
        ];
        for (i, age) in ages.iter().enumerate() {
            for name in ["a", "b"] {
                let mut doc = Document::from_pairs(
                    vec![("age", age.clone()), ("name", s(name)), ("n", Value::Int(i as i64))]
                );
                doc.ensure_id();
                plain.insert(doc.clone()).unwrap();
                indexed.insert(doc).unwrap();
            }
        }
        let mut no_age = Document::from_pairs(vec![("name", s("a"))]);
        no_age.ensure_id();
        plain.insert(no_age.clone()).unwrap();
        indexed.insert(no_age).unwrap();

        let range = |ops: Vec<(&str, Value)>| Value::Document(Document::from_pairs(ops));
        let in_values = |values: Vec<Value>|
            eq("age", Value::Document(eq("$in", Value::Array(values))));
        let mut and_name = eq("age", Value::Int(10));
        and_name.fields.insert(String::from("name"), s("a"));
        let mut and_range = eq("name", s("b"));
        and_range.fields.insert(String::from("n"), gt(2));

        let filters = vec![
            eq("age", Value::Int(10)),
            eq("age", Value::Float(10.0)),
            eq("age", Value::Int(20)),
            eq("age", Value::Null),
            eq("age", Value::Bool(true)),
            eq("age", s("10")),
            eq("age", Value::Array(vec![Value::Int(10)])),
            eq("age", Value::Int(99)),
            eq("height", Value::Int(1)),
            eq("age", gt(15)),
            in_values(vec![Value::Int(10), Value::Int(20)]),
            in_values(vec![Value::Int(99)]),
            in_values(vec![]),
            in_values(vec![Value::Int(10), Value::Array(vec![])]),
            and_name,
            and_range,
            eq("age", range(vec![("$gt", Value::Int(10))])),
            eq("age", range(vec![("$gte", Value::Int(10))])),
            eq("age", range(vec![("$lt", Value::Int(20))])),
            eq("age", range(vec![("$lte", Value::Float(10.0))])),
            eq("age", range(vec![("$gt", Value::Int(0)), ("$lt", Value::Int(20))])),
            eq("age", range(vec![("$gt", Value::Int(20)), ("$lt", Value::Int(10))])),
            eq("age", range(vec![("$gt", Value::Float(-1.0)), ("$lte", Value::Int(0))])),
            eq("age", range(vec![("$lt", Value::Float(-7.5))])),
            eq("age", range(vec![("$gte", Value::Float(-7.5))])),
            eq("age", range(vec![("$gt", Value::Int(9007199254740992))])),
            eq("age", range(vec![("$gte", Value::Int(9007199254740993))])),
            eq("age", range(vec![("$lt", Value::Int(9007199254740993))])),
            eq("age", range(vec![("$gt", Value::Float(f64::NAN))])),
            eq("age", range(vec![("$gt", Value::Float(f64::NEG_INFINITY))])),
            eq("age", range(vec![("$gt", s("a"))])),
            eq("age", range(vec![("$gte", s("")), ("$lt", s("b"))])),
            eq("age", range(vec![("$gt", Value::Bool(false))])),
            eq("age", range(vec![("$gt", Value::Null)])),
            eq("age", range(vec![("$gt", Value::Int(10)), ("$ne", Value::Int(20))])),
            eq("name", range(vec![("$gt", s("a"))])),
            eq("name", s("a")),
            Document::new()
        ];
        for filter in &filters {
            assert_eq!(
                ids(plain.find(filter, &FindOptions::default()).unwrap()),
                ids(indexed.find(filter, &FindOptions::default()).unwrap())
            );
        }
    }

    #[test]
    fn indexes_are_used_when_they_can_be() {
        let mut c = people();
        c.index("name");

        assert!(c.candidates(&eq("name", s("Sam"))).is_some());
        assert!(
            c
                .candidates(&eq("name", Value::Document(eq("$in", Value::Array(vec![s("Sam")])))))
                .is_some()
        );
        assert!(c.candidates(&eq("age", Value::Int(25))).is_none());

        c.index("age");
        let over = |n| eq("age", Value::Document(eq("$gt", Value::Int(n))));
        assert!(c.candidates(&over(18)).is_some());
        assert_eq!(c.find(&over(18), &FindOptions::default()).unwrap().len(), 2);
        assert_eq!(c.find(&over(25), &FindOptions::default()).unwrap().len(), 1);
        assert!(c.candidates(&eq("name", Value::Document(eq("$ne", s("Sam"))))).is_none());
        assert!(c.candidates(&Document::new()).is_none());
    }

    #[test]
    fn index_follows_updates_and_deletes() {
        let mut c = people();
        c.index("age");

        let filter = Document::from_pairs(vec![("age", gt(18))]);
        c.update(&filter, &inc_age(), None).unwrap();
        assert_eq!(
            c
                .find(&eq("age", Value::Int(25)), &FindOptions::default())
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            c
                .find(&eq("age", Value::Int(26)), &FindOptions::default())
                .unwrap()
                .len(),
            1
        );

        let dylan = c
            .find(&eq("age", Value::Int(26)), &FindOptions::default())
            .unwrap()[0]
            .id_field("_id")
            .unwrap();
        c.delete(&dylan);
        assert_eq!(
            c
                .find(&eq("age", Value::Int(26)), &FindOptions::default())
                .unwrap()
                .len(),
            0
        );

        c.insert(eq("age", Value::Int(26))).unwrap();
        assert_eq!(
            c
                .find(&eq("age", Value::Int(26)), &FindOptions::default())
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn index_can_be_made_after_the_data() {
        let mut c = people();
        assert!(c.index("name"));
        assert!(!c.index("name"));
        assert!(c.has_index("name"));
        assert_eq!(
            c
                .find(&eq("name", s("Sam")), &FindOptions::default())
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn find_by_id_in_a_filter() {
        let c = people();
        let id = c
            .find(&eq("name", s("Sam")), &FindOptions::default())
            .unwrap()[0]
            .id_field("_id")
            .unwrap();
        assert_eq!(
            c
                .find(&eq("_id", Value::ObjectId(id)), &FindOptions::default())
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            c
                .find(&eq("_id", Value::ObjectId(ObjectId::new())), &FindOptions::default())
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn bad_filter_is_an_error_even_when_nothing_can_match() {
        let mut c = people();
        c.index("name");
        let mut filter = eq("name", s("nobody"));
        filter.fields.insert(String::from("$nope"), Value::Int(1));
        assert!(c.find(&filter, &FindOptions::default()).is_err());
        assert!(c.update(&filter, &inc_age(), None).is_err());
    }

    #[test]
    fn count_matches_find() {
        let mut c = people();
        c.index("name");
        assert_eq!(c.count(&Document::new()).unwrap(), 3);
        assert_eq!(c.count(&Document::from_pairs(vec![("age", gt(18))])).unwrap(), 2);
        assert_eq!(c.count(&eq("name", s("Sam"))).unwrap(), 1);
        assert!(c.count(&eq("$nope", Value::Int(1))).is_err());
    }

    #[test]
    fn update_with_a_limit_changes_only_that_many() {
        let mut c = people();
        let everyone = Document::from_pairs(vec![("age", gt(0))]);

        let ids = c.update(&everyone, &inc_age(), Some(2)).unwrap();
        assert_eq!(ids.len(), 2);
        for id in &ids {
            assert!(
                !matches!(c.get(id).unwrap().fields.get("age"), Some(Value::Int(25 | 17 | 40)))
            );
        }
        assert_eq!(c.update(&everyone, &inc_age(), Some(100)).unwrap().len(), 3);
        assert_eq!(c.update(&everyone, &inc_age(), None).unwrap().len(), 3);
    }

    #[test]
    fn delete_many_removes_matches_and_keeps_indexes_right() {
        let mut c = people();
        c.index("age");

        let adults = Document::from_pairs(vec![("age", gt(18))]);
        let ids = c.delete_many(&adults, None).unwrap();
        assert_eq!(ids.len(), 2);
        for id in &ids {
            assert!(c.get(id).is_none());
        }
        assert_eq!(c.find(&adults, &FindOptions::default()).unwrap().len(), 0);
        assert_eq!(
            c
                .find(&eq("age", Value::Int(17)), &FindOptions::default())
                .unwrap()
                .len(),
            1
        );
        assert_eq!(c.count(&Document::new()).unwrap(), 1);
    }

    #[test]
    fn delete_many_with_a_limit_and_a_bad_filter() {
        let mut c = people();
        assert_eq!(c.delete_many(&Document::new(), Some(2)).unwrap().len(), 2);
        assert_eq!(c.count(&Document::new()).unwrap(), 1);

        assert!(c.delete_many(&eq("$nope", Value::Int(1)), None).is_err());
        assert_eq!(c.count(&Document::new()).unwrap(), 1);
    }

    #[test]
    fn a_limit_stops_the_search_early() {
        let mut c = Collection::new();
        for i in 0..1000 {
            c.insert(eq("n", Value::Int(i))).unwrap();
        }
        let all = Document::new();
        assert_eq!(c.matching(&all, Some(5)).unwrap().len(), 5);
        assert_eq!(c.matching(&all, Some(5000)).unwrap().len(), 1000);
        assert_eq!(c.matching(&all, None).unwrap().len(), 1000);
    }

    #[test]
    fn find_by_a_list_of_ids() {
        let mut c = people();
        let all = c.find(&Document::new(), &FindOptions::default()).unwrap();
        let ids: Vec<ObjectId> = all
            .iter()
            .map(|d| d.id_field("_id").unwrap())
            .collect();

        let ids_in = |values: Vec<Value>|
            eq("_id", Value::Document(eq("$in", Value::Array(values))));
        let two = ids_in(
            vec![Value::ObjectId(ids[0]), Value::ObjectId(ids[1]), Value::ObjectId(ids[0])]
        );
        assert!(c.candidates(&two).is_some());
        assert_eq!(c.find(&two, &FindOptions::default()).unwrap().len(), 2);

        let none = ids_in(vec![Value::ObjectId(ObjectId::new()), Value::Int(5)]);
        assert_eq!(c.find(&none, &FindOptions::default()).unwrap().len(), 0);
        assert_eq!(
            c
                .find(&ids_in(vec![]), &FindOptions::default())
                .unwrap()
                .len(),
            0
        );

        c.delete(&ids[0]);
        assert_eq!(c.find(&two, &FindOptions::default()).unwrap().len(), 1);
    }

    fn sorted_by(field: &str, direction: Direction) -> FindOptions {
        FindOptions { sort: vec![(field.to_string(), direction)], ..FindOptions::default() }
    }

    fn ages_of(docs: Vec<&Document>) -> Vec<i64> {
        docs.iter()
            .map(|d| {
                match d.fields.get("age") {
                    Some(Value::Int(n)) => *n,
                    _ => -1,
                }
            })
            .collect()
    }

    #[test]
    fn find_sorts_skips_and_limits() {
        let c = people();
        let everyone = Document::new();

        let asc = sorted_by("age", Direction::Ascending);
        assert_eq!(ages_of(c.find(&everyone, &asc).unwrap()), vec![17, 25, 40]);
        let desc = sorted_by("age", Direction::Descending);
        assert_eq!(ages_of(c.find(&everyone, &desc).unwrap()), vec![40, 25, 17]);

        let page = FindOptions {
            skip: 1,
            limit: Some(1),
            ..sorted_by("age", Direction::Ascending)
        };
        assert_eq!(ages_of(c.find(&everyone, &page).unwrap()), vec![25]);

        let first = FindOptions { limit: Some(2), ..FindOptions::default() };
        assert_eq!(c.find(&everyone, &first).unwrap().len(), 2);
    }

    #[test]
    fn find_sorts_only_what_matches() {
        let c = people();
        let adults = Document::from_pairs(vec![("age", gt(18))]);
        let desc = sorted_by("age", Direction::Descending);
        assert_eq!(ages_of(c.find(&adults, &desc).unwrap()), vec![40, 25]);

        let one = FindOptions { limit: Some(1), ..sorted_by("age", Direction::Descending) };
        assert_eq!(ages_of(c.find(&adults, &one).unwrap()), vec![40]);
    }

    #[test]
    fn find_sorts_mixed_values() {
        let mut c = Collection::new();
        for value in [
            s("b"),
            Value::Int(2),
            Value::Null,
            s("a"),
            Value::Float(1.5),
            Value::Bool(true),
        ] {
            c.insert(eq("v", value)).unwrap();
        }
        c.insert(Document::new()).unwrap();

        let found = c.find(&Document::new(), &sorted_by("v", Direction::Ascending)).unwrap();
        let kinds: Vec<&str> = found
            .iter()
            .map(|d| {
                match d.fields.get("v") {
                    None | Some(Value::Null) => "null",
                    Some(Value::Int(_) | Value::Float(_)) => "number",
                    Some(Value::String(_)) => "string",
                    _ => "other",
                }
            })
            .collect();
        assert_eq!(kinds, ["null", "null", "number", "number", "string", "string", "other"]);
    }

    #[test]
    fn a_limit_without_a_sort_stops_the_search() {
        let mut c = Collection::new();
        for i in 0..100 {
            c.insert(eq("n", Value::Int(i))).unwrap();
        }
        let options = FindOptions { skip: 10, limit: Some(5), ..FindOptions::default() };
        assert_eq!(c.find(&Document::new(), &options).unwrap().len(), 5);

        let past_the_end = FindOptions { skip: 98, limit: Some(5), ..FindOptions::default() };
        assert_eq!(c.find(&Document::new(), &past_the_end).unwrap().len(), 2);
    }

    #[test]
    fn find_options_work_through_an_index() {
        let mut c = Collection::new();
        c.index("n");
        for i in 0..50 {
            c.insert(eq("n", Value::Int(i % 5))).unwrap();
        }
        let filter = eq("n", Value::Int(3));
        let options = FindOptions { skip: 2, limit: Some(4), ..FindOptions::default() };
        assert_eq!(c.find(&filter, &options).unwrap().len(), 4);
        assert_eq!(c.find(&filter, &FindOptions::default()).unwrap().len(), 10);
    }

    fn resident(zip: i64, name: &str) -> Document {
        let mut doc = Document::from_pairs(vec![("name", s(name))]);
        doc.set_path("address.zip", Value::Int(zip)).unwrap();
        doc.set_path("address.city.name", s(if zip < 20 { "Leeds" } else { "York" })).unwrap();
        doc
    }

    #[test]
    fn an_index_on_a_path_gives_the_same_answers_as_a_scan() {
        let mut plain = Collection::new();
        let mut indexed = Collection::new();
        indexed.index("address.zip");
        indexed.index("address.city.name");

        for zip in [5, 10, 10, 15, 20, 25, 30] {
            let mut doc = resident(zip, "n");
            doc.ensure_id();
            plain.insert(doc.clone()).unwrap();
            indexed.insert(doc).unwrap();
        }
        let mut without = Document::from_pairs(vec![("name", s("none"))]);
        without.ensure_id();
        plain.insert(without.clone()).unwrap();
        indexed.insert(without).unwrap();

        let filters = vec![
            eq("address.zip", Value::Int(10)),
            eq("address.zip", Value::Float(10.0)),
            eq("address.zip", Value::Int(99)),
            eq("address.zip", Value::Document(eq("$gt", Value::Int(10)))),
            eq("address.zip", Value::Document(eq("$lte", Value::Int(15)))),
            eq(
                "address.zip",
                Value::Document(eq("$in", Value::Array(vec![Value::Int(5), Value::Int(30)])))
            ),
            eq("address.city.name", s("Leeds")),
            eq("address.city.name", s("York")),
            eq("address.city.name", Value::Document(eq("$gt", s("L")))),
            eq("address.nothing", Value::Int(1)),
            eq("name.first", s("n"))
        ];
        for filter in &filters {
            let (a, b) = (
                plain.find(filter, &FindOptions::default()),
                indexed.find(filter, &FindOptions::default()),
            );
            assert_eq!(ids(a.unwrap()), ids(b.unwrap()));
        }
        assert!(indexed.candidates(&filters[0]).is_some());
        assert!(indexed.candidates(&filters[3]).is_some());
    }

    #[test]
    fn an_index_on_a_path_follows_updates() {
        let mut c = Collection::new();
        c.index("address.zip");
        c.insert(resident(10, "a")).unwrap();
        c.insert(resident(20, "b")).unwrap();

        let tens = eq("address.zip", Value::Int(10));
        let by_name = |name: &str| eq("name", s(name));
        let bump = Document::from_pairs(
            vec![(
                "$inc",
                Value::Document(Document::from_pairs(vec![("address.zip", Value::Int(1))])),
            )]
        );
        c.update(&by_name("a"), &bump, None).unwrap();

        assert_eq!(c.find(&tens, &FindOptions::default()).unwrap().len(), 0);
        assert_eq!(
            c
                .find(&eq("address.zip", Value::Int(11)), &FindOptions::default())
                .unwrap()
                .len(),
            1
        );

        let set = Document::from_pairs(
            vec![(
                "$set",
                Value::Document(
                    Document::from_pairs(
                        vec![("address", Value::Document(eq("zip", Value::Int(10))))]
                    )
                ),
            )]
        );
        c.update(&by_name("b"), &set, None).unwrap();
        assert_eq!(c.find(&tens, &FindOptions::default()).unwrap().len(), 1);
        assert_eq!(
            c
                .find(&eq("address.zip", Value::Int(20)), &FindOptions::default())
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn an_index_on_a_path_can_be_made_after_the_data() {
        let mut c = Collection::new();
        c.insert(resident(10, "a")).unwrap();
        c.insert(resident(20, "b")).unwrap();
        c.index("address.zip");
        let over = eq("address.zip", Value::Document(eq("$gt", Value::Int(15))));
        assert_eq!(c.find(&over, &FindOptions::default()).unwrap().len(), 1);
        assert!(c.candidates(&over).is_some());
    }

    const TWO_53: i64 = 9007199254740992;

    fn values_of_every_kind() -> Vec<Value> {
        let doc = |n: i64| Value::Document(eq("a", Value::Int(n)));
        vec![
            Value::Null,
            Value::Int(1),
            Value::Float(1.0),
            Value::Int(2),
            Value::Float(2.5),
            Value::Float(f64::NAN),
            Value::Float(f64::NAN),
            Value::Float(-0.0),
            Value::Int(0),
            Value::Int(-7),
            Value::Float(1e300),
            Value::Int(i64::MAX),
            Value::Int(TWO_53),
            Value::Int(TWO_53 + 1),
            Value::Float(TWO_53 as f64),
            Value::Float(f64::NEG_INFINITY),
            s("a"),
            s("a"),
            s("b"),
            s(""),
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(true),
            Value::Array(vec![Value::Int(1)]),
            Value::Array(vec![]),
            doc(1),
            doc(2),
            Value::Document(Document::new()),
            Value::ObjectId(ObjectId::new()),
            Value::ObjectId(ObjectId::new())
        ]
    }

    fn in_order(c: &Collection, filter: &Document, options: &FindOptions) -> Vec<String> {
        c.find(filter, options)
            .unwrap()
            .iter()
            .map(|doc| doc.id_field("_id").unwrap().to_string())
            .collect()
    }

    fn pair() -> (Collection, Collection) {
        pair_of(
            values_of_every_kind()
                .into_iter()
                .filter(|v| !matches!(v, Value::Array(_)))
                .collect()
        )
    }

    fn pair_of(values: Vec<Value>) -> (Collection, Collection) {
        let (mut plain, mut indexed) = (Collection::new(), Collection::new());
        indexed.index("v");

        let mut docs: Vec<Document> = values
            .into_iter()
            .enumerate()
            .map(|(i, v)| Document::from_pairs(vec![("v", v), ("g", Value::Int((i as i64) % 3))]))
            .collect();
        docs.push(Document::from_pairs(vec![("v", Value::Int(1)), ("g", Value::Int(0))]));
        docs.push(Document::from_pairs(vec![("v", s("a")), ("g", Value::Int(1))]));
        docs.push(Document::from_pairs(vec![("g", Value::Int(2))]));
        docs.push(Document::from_pairs(vec![("g", Value::Int(0))]));
        docs.push(Document::new());

        for mut doc in docs {
            doc.ensure_id();
            plain.insert(doc.clone()).unwrap();
            indexed.insert(doc).unwrap();
        }
        (plain, indexed)
    }

    fn same_answers(plain: &Collection, indexed: &Collection) {
        let group = |n: i64| eq("g", Value::Int(n));
        let filters = vec![
            Document::new(),
            group(1),
            eq("g", Value::Document(eq("$gt", Value::Int(0)))),
            Document::from_pairs(
                vec![(
                    "$or",
                    Value::Array(vec![Value::Document(group(0)), Value::Document(group(2))]),
                )]
            ),
            eq("v", Value::Int(1)),
            eq("v", Value::Document(eq("$gte", Value::Int(1)))),
            eq("g", Value::Int(99))
        ];

        for filter in &filters {
            for direction in [Direction::Ascending, Direction::Descending] {
                for skip in [0, 1, 3, 10, 100] {
                    for limit in [1, 2, 5, 17, 1000] {
                        let options = FindOptions {
                            sort: vec![(String::from("v"), direction)],
                            skip,
                            limit: Some(limit),
                        };
                        assert_eq!(
                            in_order(plain, filter, &options),
                            in_order(indexed, filter, &options),
                            "{:?} skip {} limit {}",
                            direction,
                            skip,
                            limit
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn sorting_through_an_index_gives_the_same_answer_as_sorting() {
        let (plain, indexed) = pair();
        same_answers(&plain, &indexed);

        let options = FindOptions {
            sort: vec![(String::from("v"), Direction::Ascending)],
            limit: Some(5),
            ..FindOptions::default()
        };
        assert!(indexed.find_in_index_order(&Document::new(), &options).unwrap().is_some());
        assert!(plain.find_in_index_order(&Document::new(), &options).unwrap().is_none());
    }

    #[test]
    fn with_arrays_in_the_field_a_sort_is_done_without_the_index_and_is_the_same() {
        let (plain, indexed) = pair_of(values_of_every_kind());
        same_answers(&plain, &indexed);

        let options = FindOptions {
            sort: vec![(String::from("v"), Direction::Ascending)],
            limit: Some(5),
            ..FindOptions::default()
        };
        assert!(indexed.find_in_index_order(&Document::new(), &options).unwrap().is_none());
    }

    #[test]
    fn the_index_stays_right_through_updates_and_deletes() {
        let (mut plain, mut indexed) = pair();

        let set_v = |value: Value| {
            Document::from_pairs(
                vec![("$set", Value::Document(Document::from_pairs(vec![("v", value)])))]
            )
        };
        let group = |n: i64| eq("g", Value::Int(n));

        let numbers_in_group_0 = Document::from_pairs(
            vec![("g", Value::Int(0)), ("v", Value::Document(eq("$gt", Value::Int(0))))]
        );
        for collection in [&mut plain, &mut indexed] {
            collection.update(&group(2), &set_v(s("changed")), None).unwrap();
            collection.update(&numbers_in_group_0, &set_v(Value::Float(f64::NAN)), None).unwrap();
            collection.delete_many(&eq("v", s("a")), None).unwrap();
        }
        // update has no way to take a field away, so the other direction is a delete and insert
        same_answers(&plain, &indexed);

        let mut again = eq("g", Value::Int(7));
        again.ensure_id();
        plain.insert(again.clone()).unwrap();
        indexed.insert(again).unwrap();
        same_answers(&plain, &indexed);
    }

    #[test]
    fn a_sort_that_is_not_indexed_or_has_no_limit_does_not_use_the_index() {
        let (_, indexed) = pair();
        let none = Document::new();

        let by = |field: &str, limit: Option<usize>| FindOptions {
            sort: vec![(field.to_string(), Direction::Ascending)],
            limit,
            ..FindOptions::default()
        };
        assert!(
            indexed
                .find_in_index_order(&none, &by("g", Some(3)))
                .unwrap()
                .is_none()
        );
        assert!(indexed.find_in_index_order(&none, &by("v", None)).unwrap().is_none());
        assert!(indexed.find_in_index_order(&none, &FindOptions::default()).unwrap().is_none());

        let two = FindOptions {
            sort: vec![
                (String::from("v"), Direction::Ascending),
                (String::from("g"), Direction::Ascending)
            ],
            limit: Some(3),
            ..FindOptions::default()
        };
        assert!(indexed.find_in_index_order(&none, &two).unwrap().is_none());

        let mut c = Collection::new();
        c.index("v");
        c.index("g");
        for i in 0..1000 {
            let group = if i == 0 { 1 } else { 0 };
            c.insert(
                Document::from_pairs(vec![("v", Value::Int(i)), ("g", Value::Int(group))])
            ).unwrap();
        }
        let few = eq("g", Value::Int(1));
        assert!(
            c
                .find_in_index_order(&few, &by("v", Some(3)))
                .unwrap()
                .is_none()
        );
        let most = eq("g", Value::Int(0));
        assert!(
            c
                .find_in_index_order(&most, &by("v", Some(3)))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_bad_filter_is_an_error_through_the_index_too() {
        let (_, indexed) = pair();
        let options = FindOptions {
            sort: vec![(String::from("v"), Direction::Ascending)],
            limit: Some(3),
            ..FindOptions::default()
        };
        assert!(indexed.find(&eq("$nope", Value::Int(1)), &options).is_err());
        assert!(
            indexed.find(&eq("g", Value::Document(eq("$in", Value::Int(1)))), &options).is_err()
        );
    }

    fn op(name: &str, value: Value) -> Value {
        Value::Document(eq(name, value))
    }

    fn list(items: Vec<Value>) -> Value {
        Value::Array(items)
    }

    fn ints(numbers: &[i64]) -> Value {
        list(
            numbers
                .iter()
                .map(|n| Value::Int(*n))
                .collect()
        )
    }

    fn priced(prices: &[i64]) -> Value {
        list(
            prices
                .iter()
                .map(|p| Value::Document(eq("price", Value::Int(*p))))
                .collect()
        )
    }

    fn collections_with_arrays() -> (Collection, Collection) {
        let (mut plain, mut indexed) = (Collection::new(), Collection::new());
        for field in ["tags", "scores", "items.price", "one"] {
            indexed.index(field);
        }

        let docs = vec![
            vec![
                ("tags", list(vec![s("red"), s("blue")])),
                ("scores", ints(&[1, 9])),
                ("items", priced(&[5, 20])),
                ("one", s("red"))
            ],
            vec![
                ("tags", list(vec![s("red")])),
                ("scores", ints(&[5, 5, 5])),
                ("items", priced(&[5])),
                ("one", Value::Int(1))
            ],
            vec![
                ("tags", list(vec![])),
                ("scores", ints(&[])),
                ("items", priced(&[])),
                ("one", Value::Null)
            ],
            vec![
                ("tags", s("red")),
                ("scores", Value::Int(9)),
                ("items", Value::Document(eq("price", Value::Int(5)))),
                ("one", ints(&[1]))
            ],
            vec![
                ("tags", list(vec![Value::Null, s("green")])),
                ("scores", list(vec![Value::Float(1.0), Value::Float(f64::NAN)])),
                ("items", priced(&[7, 7])),
                ("one", s("blue"))
            ],
            vec![
                ("tags", list(vec![list(vec![s("red")]), s("blue")])),
                ("scores", list(vec![ints(&[1]), Value::Int(2)])),
                ("items", list(vec![Value::Int(5), Value::Document(eq("price", s("5")))])),
                ("one", Value::Bool(true))
            ],
            vec![("other", Value::Int(1))],
            vec![
                ("tags", list(vec![s("red"), s("red"), s("blue")])),
                ("scores", ints(&[100])),
                ("items", priced(&[20, 20])),
                ("one", s("red"))
            ]
        ];
        for pairs in docs {
            let mut doc = Document::from_pairs(pairs);
            doc.ensure_id();
            plain.insert(doc.clone()).unwrap();
            indexed.insert(doc).unwrap();
        }
        (plain, indexed)
    }

    fn array_filters() -> Vec<Document> {
        let ranged = |a: (&str, Value), b: (&str, Value)| {
            Value::Document(Document::from_pairs(vec![a, b]))
        };
        vec![
            eq("tags", s("red")),
            eq("tags", s("blue")),
            eq("tags", s("none")),
            eq("tags", Value::Null),
            eq("tags", list(vec![s("red")])),
            eq("tags", list(vec![])),
            eq("tags", op("$in", list(vec![s("green"), s("blue")]))),
            eq("tags", op("$in", list(vec![list(vec![s("red")]), s("none")]))),
            eq("tags", op("$gt", s("g"))),
            eq("tags", op("$all", list(vec![s("red"), s("blue")]))),
            eq("tags", op("$size", Value::Int(2))),
            eq("tags", op("$ne", s("red"))),
            eq("scores", Value::Int(1)),
            eq("scores", Value::Float(9.0)),
            eq("scores", Value::Int(5)),
            eq("scores", op("$gt", Value::Int(8))),
            eq("scores", op("$gte", Value::Int(100))),
            eq("scores", op("$lt", Value::Int(2))),
            eq("scores", ranged(("$gt", Value::Int(2)), ("$lt", Value::Int(9)))),
            eq("scores", ranged(("$gt", Value::Int(2)), ("$lte", Value::Int(2)))),
            eq("scores", op("$elemMatch", ranged(("$gt", Value::Int(2)), ("$lt", Value::Int(9))))),
            eq("scores", op("$in", list(vec![Value::Int(1), Value::Int(100)]))),
            eq("scores", op("$gt", Value::Float(f64::NAN))),
            eq("items.price", Value::Int(5)),
            eq("items.price", Value::Int(20)),
            eq("items.price", s("5")),
            eq("items.price", op("$gt", Value::Int(6))),
            eq("items.price", op("$lt", Value::Int(6))),
            eq("items.price", op("$gte", s("0"))),
            eq("items.price", op("$in", list(vec![Value::Int(7), Value::Int(100)]))),
            eq("items", op("$elemMatch", Value::Document(eq("price", op("$gt", Value::Int(6)))))),
            eq("one", s("red")),
            eq("one", Value::Int(1)),
            eq("one", op("$in", list(vec![Value::Int(1), s("blue")]))),
            Document::from_pairs(vec![("tags", s("red")), ("scores", op("$gt", Value::Int(4)))]),
            Document::new()
        ]
    }

    fn arrays_answer_the_same(plain: &Collection, indexed: &Collection) {
        for (i, filter) in array_filters().iter().enumerate() {
            let (a, b) = (
                plain.find(filter, &FindOptions::default()),
                indexed.find(filter, &FindOptions::default()),
            );
            assert_eq!(ids(a.unwrap()), ids(b.unwrap()), "filter number {}", i);
        }
    }

    #[test]
    fn an_index_gives_the_same_answers_as_a_scan_with_arrays_too() {
        let (plain, indexed) = collections_with_arrays();
        arrays_answer_the_same(&plain, &indexed);

        for filter in [
            eq("tags", s("red")),
            eq("scores", op("$gt", Value::Int(8))),
            eq("items.price", Value::Int(5)),
            eq("tags", op("$in", list(vec![s("green")]))),
        ] {
            assert!(indexed.candidates(&filter).is_some());
        }
        for filter in [
            eq("tags", list(vec![s("red")])),
            eq("tags", op("$all", list(vec![s("red")]))),
        ] {
            assert!(indexed.candidates(&filter).is_none());
        }
    }

    #[test]
    fn a_document_is_found_once_however_many_of_its_elements_match() {
        let (_, indexed) = collections_with_arrays();
        let found = indexed.find(&eq("tags", s("red")), &FindOptions::default()).unwrap();
        assert_eq!(found.len(), 4);
        let all = ids(found);
        let mut unique = all.clone();
        unique.dedup();
        assert_eq!(all, unique);

        let two = eq("items.price", op("$in", list(vec![Value::Int(5), Value::Int(20)])));
        let found = ids(indexed.find(&two, &FindOptions::default()).unwrap());
        let mut unique = found.clone();
        unique.dedup();
        assert_eq!(found, unique);
    }

    #[test]
    fn the_index_follows_changes_to_arrays() {
        let (mut plain, mut indexed) = collections_with_arrays();

        let set = |path: &str, value: Value| {
            Document::from_pairs(
                vec![("$set", Value::Document(Document::from_pairs(vec![(path, value)])))]
            )
        };
        let inc = |path: &str| {
            Document::from_pairs(
                vec![("$inc", Value::Document(Document::from_pairs(vec![(path, Value::Int(1))])))]
            )
        };
        let with_list = |field: &str| eq(field, Value::Document(eq("$size", Value::Int(1))));

        for c in [&mut plain, &mut indexed] {
            c.update(&eq("tags", s("blue")), &set("tags.0", s("purple")), None).unwrap();
            c.update(
                &with_list("tags"),
                &set("tags", list(vec![s("red"), s("pink")])),
                None
            ).unwrap();
            c.update(
                &eq("scores", Value::Int(100)),
                &set("scores.1", Value::Int(7)),
                None
            ).unwrap();
            c.update(&eq("items.price", Value::Int(20)), &inc("items.0.price"), None).unwrap();
            c.update(
                &eq("items.price", Value::Int(7)),
                &set("items.2", Value::Document(eq("price", Value::Int(3)))),
                None
            ).unwrap();
            c.delete_many(&eq("scores", Value::Int(9)), None).unwrap();
        }
        arrays_answer_the_same(&plain, &indexed);

        let mut again = Document::from_pairs(vec![("tags", list(vec![s("red"), s("blue")]))]);
        again.ensure_id();
        plain.insert(again.clone()).unwrap();
        indexed.insert(again).unwrap();
        arrays_answer_the_same(&plain, &indexed);
    }

    #[test]
    fn sorting_through_an_index_still_works_when_values_are_arrays() {
        let mut c = Collection::new();
        c.index("tags");
        for pairs in [
            vec![("tags", list(vec![s("b"), s("a")]))],
            vec![("tags", s("a"))],
            vec![("tags", list(vec![s("a")]))],
            vec![("other", Value::Int(1))],
        ] {
            let mut doc = Document::from_pairs(pairs);
            doc.ensure_id();
            c.insert(doc).unwrap();
        }
        let options = FindOptions {
            sort: vec![(String::from("tags"), Direction::Ascending)],
            limit: Some(10),
            ..FindOptions::default()
        };
        assert!(c.find_in_index_order(&Document::new(), &options).unwrap().is_none());
        let found = c.find(&Document::new(), &options).unwrap();
        assert_eq!(found.len(), 4);
        assert!(found[0].fields.get("tags").is_none());
        assert!(found[1..].iter().all(|d| d.fields.get("tags").is_some()));
    }

    #[test]
    fn an_index_still_answers_for_ranges_over_values_it_cannot_sort() {
        let (mut plain, mut indexed) = (Collection::new(), Collection::new());
        indexed.index("v");
        let mut sorted: Vec<ObjectId> = (0..6).map(|_| ObjectId::new()).collect();
        sorted.sort();

        let values = vec![
            Value::Bool(true),
            Value::Bool(false),
            Value::Null,
            Value::ObjectId(sorted[1]),
            Value::ObjectId(sorted[3]),
            Value::Array(vec![Value::Bool(true), Value::ObjectId(sorted[2])]),
            Value::Document(eq("x", Value::Int(1))),
            Value::Int(5)
        ];
        for value in values {
            let mut doc = eq("v", value);
            doc.ensure_id();
            plain.insert(doc.clone()).unwrap();
            indexed.insert(doc).unwrap();
        }

        let ranged = |name: &str, value: Value| eq("v", op(name, value));
        let filters = vec![
            ranged("$gte", Value::Bool(true)),
            ranged("$lte", Value::Bool(false)),
            ranged("$gt", Value::Bool(false)),
            ranged("$lt", Value::Bool(true)),
            ranged("$gte", Value::Null),
            ranged("$lte", Value::Null),
            ranged("$gt", Value::Null),
            ranged("$gte", Value::ObjectId(sorted[1])),
            ranged("$gt", Value::ObjectId(sorted[1])),
            ranged("$lt", Value::ObjectId(sorted[3])),
            ranged("$lte", Value::ObjectId(sorted[3])),
            ranged("$gte", Value::ObjectId(sorted[5])),
            ranged("$gte", Value::Document(eq("x", Value::Float(1.0)))),
            ranged("$lte", Value::Array(vec![Value::Bool(true), Value::ObjectId(sorted[2])])),
            ranged("$gte", Value::Int(5))
        ];
        for (i, filter) in filters.iter().enumerate() {
            let (a, b) = (
                plain.find(filter, &FindOptions::default()),
                indexed.find(filter, &FindOptions::default()),
            );
            assert_eq!(ids(a.unwrap()), ids(b.unwrap()), "filter number {}", i);
        }
        assert_eq!(plain.find(&filters[0], &FindOptions::default()).unwrap().len(), 2);
        assert_eq!(plain.find(&filters[4], &FindOptions::default()).unwrap().len(), 1);
    }

    #[test]
    fn a_range_on_the_id_finds_the_documents_after_it() {
        let mut c = Collection::new();
        let mut made = Vec::new();
        for n in 0..10 {
            made.push(c.insert(eq("n", Value::Int(n))).unwrap());
        }
        made.sort();
        let after = eq("_id", op("$gt", Value::ObjectId(made[6])));
        assert_eq!(c.find(&after, &FindOptions::default()).unwrap().len(), 3);
        let upto = eq("_id", op("$lte", Value::ObjectId(made[2])));
        assert_eq!(c.find(&upto, &FindOptions::default()).unwrap().len(), 3);
        let page = FindOptions {
            sort: vec![(String::from("_id"), Direction::Ascending)],
            limit: Some(2),
            ..FindOptions::default()
        };
        let next = c.find(&after, &page).unwrap();
        assert_eq!(next.len(), 2);
        assert!(next[0].id_field("_id").unwrap() == made[7]);
    }

    fn indexed_equals_scan(fields: &[&str], docs: Vec<Document>, filters: Vec<Document>) {
        let (mut plain, mut indexed) = (Collection::new(), Collection::new());
        for field in fields {
            indexed.index(field);
        }
        for mut doc in docs {
            doc.ensure_id();
            plain.insert(doc.clone()).unwrap();
            indexed.insert(doc).unwrap();
        }
        for (i, filter) in filters.iter().enumerate() {
            let (a, b) = (
                plain.find(filter, &FindOptions::default()),
                indexed.find(filter, &FindOptions::default()),
            );
            assert_eq!(ids(a.unwrap()), ids(b.unwrap()), "filter number {}", i);
        }
    }

    #[test]
    fn string_bounds_that_cannot_both_be_met_by_one_value_can_be_met_by_two_elements() {
        let doc = eq("arr", list(vec![s("1"), s("b")]));
        let both = Value::Document(Document::from_pairs(vec![("$gt", s("ab")), ("$lte", s("a"))]));
        let scalar = eq("arr", s("b"));
        let filter = eq("arr", both);

        indexed_equals_scan(&["arr"], vec![doc.clone(), scalar.clone()], vec![filter.clone()]);
        let mut c = Collection::new();
        c.index("arr");
        c.insert(doc).unwrap();
        c.insert(scalar).unwrap();
        assert_eq!(c.find(&filter, &FindOptions::default()).unwrap().len(), 1);
        let numbers = eq(
            "arr",
            Value::Document(
                Document::from_pairs(vec![("$gt", Value::Int(8)), ("$lte", Value::Int(2))])
            )
        );
        indexed_equals_scan(
            &["arr"],
            vec![eq("arr", ints(&[1, 9])), eq("arr", Value::Int(5))],
            vec![numbers]
        );
    }

    #[test]
    fn a_document_that_is_a_value_and_has_other_values_through_the_array_is_found_by_both_bounds() {
        // list.0 is 8 directly and 1 through the document that has a field called 0
        let doc = eq("list", list(vec![Value::Int(8), Value::Document(eq("0", Value::Int(1)))]));
        let between = Value::Document(
            Document::from_pairs(vec![("$gt", Value::Int(2)), ("$lt", Value::Int(5))])
        );
        let filters = vec![
            eq("list.0", between.clone()),
            eq("list.0", op("$gt", Value::Int(7))),
            eq("list.0", op("$lt", Value::Int(2))),
            eq(
                "list.0",
                Value::Document(
                    Document::from_pairs(vec![("$gt", Value::Int(9)), ("$lt", Value::Int(0))])
                )
            ),
            eq(
                "list.0",
                Value::Document(Document::from_pairs(vec![("$gte", s("a")), ("$lte", s("b"))]))
            )
        ];
        indexed_equals_scan(&["list.0"], vec![doc, eq("list", ints(&[3]))], filters);
    }

    #[test]
    fn a_limit_of_zero_through_the_index_is_nothing() {
        let (_, indexed) = pair();
        let options = FindOptions {
            sort: vec![(String::from("v"), Direction::Ascending)],
            limit: Some(0),
            ..FindOptions::default()
        };
        assert!(indexed.find_in_index_order(&Document::new(), &options).unwrap().is_some());
        assert!(indexed.find(&Document::new(), &options).unwrap().is_empty());
        let plain = Collection::new();
        assert!(plain.find(&Document::new(), &options).unwrap().is_empty());
    }

    fn json_doc(text: &str) -> Document {
        let Value::Document(doc) = crate::document::json::from_json(text).unwrap() else {
            panic!("not a document: {}", text)
        };
        doc
    }

    fn many_docs() -> Vec<Document> {
        [
            r#"{"a":1,"tags":["x","y"],"n":{"v":5}}"#,
            r#"{"a":2,"tags":["y"],"n":{"v":null}}"#,
            r#"{"a":2.0,"tags":[],"n":{}}"#,
            r#"{"a":"two","tags":"y","n":{"v":8}}"#,
            r#"{"a":null,"tags":[1,2,3]}"#,
            r#"{"tags":["x"],"n":{"v":[1,9]}}"#,
            r#"{"a":[1,5],"tags":null,"n":3}"#,
            r#"{"a":10,"n":{"v":-7}}"#,
            r#"{"a":{"b":1}}"#,
            r#"{}"#,
        ]
            .iter()
            .map(|text| json_doc(text))
            .collect()
    }

    fn operator_filters() -> Vec<Document> {
        [
            r#"{"a":{"$exists":true}}"#,
            r#"{"a":{"$exists":false}}"#,
            r#"{"a":{"$exists":true,"$gt":1}}"#,
            r#"{"a":{"$gte":1,"$not":{"$gt":5}}}"#,
            r#"{"a":{"$not":{"$gt":1}}}"#,
            r#"{"a":{"$nin":[1,2]}}"#,
            r#"{"a":{"$nin":[1,"two"],"$lt":9}}"#,
            r#"{"a":{"$mod":[2,0]}}"#,
            r#"{"a":{"$mod":[5,0],"$gte":2}}"#,
            r#"{"a":{"$type":"number"}}"#,
            r#"{"a":{"$type":["string","null"]}}"#,
            r#"{"tags":{"$exists":true}}"#,
            r#"{"tags":{"$nin":["x"]}}"#,
            r#"{"tags":{"$not":{"$size":0}}}"#,
            r#"{"tags":{"$type":"array"}}"#,
            r#"{"tags":"x","a":{"$exists":false}}"#,
            r#"{"n.v":{"$exists":true}}"#,
            r#"{"n.v":{"$type":"int"}}"#,
            r#"{"n.v":{"$not":{"$gt":5}}}"#,
            r#"{"n.v":{"$mod":[2,1],"$lt":9}}"#,
            r#"{"$or":[{"a":{"$exists":false}},{"a":{"$mod":[2,0]}}]}"#,
        ]
            .iter()
            .map(|text| json_doc(text))
            .collect()
    }

    #[test]
    fn the_new_filter_operators_give_the_same_answers_with_and_without_an_index() {
        indexed_equals_scan(&["a", "tags", "n.v"], many_docs(), operator_filters());
        indexed_equals_scan(&["a"], many_docs(), operator_filters());
    }

    #[test]
    fn the_new_updates_keep_every_index_as_right_as_a_scan() {
        let (mut plain, mut indexed) = (Collection::new(), Collection::new());
        for field in ["a", "tags", "n.v"] {
            indexed.index(field);
        }
        for mut doc in many_docs() {
            doc.ensure_id();
            plain.insert(doc.clone()).unwrap();
            indexed.insert(doc).unwrap();
        }

        let mut filters = operator_filters();
        for text in [
            r#"{"tags":"x"}"#,
            r#"{"tags":"z"}"#,
            r#"{"tags":{"$in":["x","w"]}}"#,
            r#"{"a":5}"#,
            r#"{"a":{"$gt":3}}"#,
            r#"{"a":{"$lte":2}}"#,
            r#"{"n.v":{"$gte":0}}"#,
            r#"{"n.v":9}"#,
        ] {
            filters.push(json_doc(text));
        }

        let mut worked = 0;
        for (i, (filter, update)) in [
            (r#"{"tags":{"$type":"array"}}"#, r#"{"$push":{"tags":"z"}}"#),
            (r#"{"tags":{"$type":"array"},"a":{"$gt":1}}"#, r#"{"$pull":{"tags":"y"}}"#),
            (r#"{"a":2}"#, r#"{"$mul":{"a":2}}"#),
            (r#"{"tags":"x"}"#, r#"{"$unset":{"n.v":""}}"#),
            (r#"{"a":4}"#, r#"{"$push":{"tags":{"$each":["w","x",3]}}}"#),
            (r#"{"n.v":{"$type":"array"}}"#, r#"{"$push":{"n.v":4}}"#),
            (r#"{"tags":"w"}"#, r#"{"$pull":{"tags":{"$in":["z","w"]}}}"#),
            (r#"{"a":{"$mod":[4,0]}}"#, r#"{"$unset":{"a":""},"$mul":{"b":3}}"#),
            (r#"{"n.v":{"$type":"array"}}"#, r#"{"$pull":{"n.v":{"$gt":0}}}"#),
            (r#"{"tags":{"$type":"array"}}"#, r#"{"$addToSet":{"tags":{"$each":["x","new"]}}}"#),
            (
                r#"{"tags":{"$type":"array"}}"#,
                r#"{"$push":{"tags":{"$each":["q"],"$position":0,"$sort":1,"$slice":-4}}}"#,
            ),
            (r#"{"a":2}"#, r#"{"$min":{"a":-5}}"#),
            (r#"{"a":10}"#, r#"{"$max":{"a":50},"$rename":{"n.v":"n.w"}}"#),
            (r#"{"tags":{"$type":"array"}}"#, r#"{"$pop":{"tags":1}}"#),
            (r#"{"tags":"new"}"#, r#"{"$rename":{"tags":"labels"}}"#),
            (r#"{"a":{"$type":"array"}}"#, r#"{"$inc":{"a.$[]":1}}"#),
            (
                r#"{"tags":{"$type":"array"}}"#,
                r#"{"$set":{"tags.$[t]":"S"},"$arrayFilters":[{"t":{"$type":"string"}}]}"#,
            ),
            (r#"{"tags":"S"}"#, r#"{"$set":{"tags.$":"T"}}"#),
            (r#"{"tags":{"$exists":true}}"#, r#"{"$currentDate":{"stamp":true}}"#),
            (r#"{}"#, r#"{"$push":{"tags":"nope"}}"#),
        ]
            .iter()
            .enumerate() {
            let (filter, update) = (json_doc(filter), json_doc(update));
            let a = plain.update(&filter, &update, None);
            let b = indexed.update(&filter, &update, None);
            assert_eq!(a.is_ok(), b.is_ok(), "update number {}", i);
            worked += usize::from(a.is_ok());

            for (j, filter) in filters.iter().enumerate() {
                let (x, y) = (
                    plain.find(filter, &FindOptions::default()),
                    indexed.find(filter, &FindOptions::default()),
                );
                assert_eq!(ids(x.unwrap()), ids(y.unwrap()), "update {} filter {}", i, j);
            }
        }
        assert!(worked >= 17, "{}", worked);
    }

    #[test]
    fn dates_in_an_index_answer_the_same_as_a_scan_and_sort_in_order() {
        let docs: Vec<Document> = [
            r#"{"d":{"$date":300}}"#,
            r#"{"d":{"$date":100}}"#,
            r#"{"d":{"$date":200},"n":1}"#,
            r#"{"d":{"$date":100},"n":2}"#,
            r#"{"d":300}"#,
            r#"{"d":"x"}"#,
            r#"{"d":[{"$date":100},{"$date":400}]}"#,
            r#"{}"#,
        ]
            .iter()
            .map(|text| json_doc(text))
            .collect();
        let filters: Vec<Document> = [
            r#"{"d":{"$date":100}}"#,
            r#"{"d":{"$gt":{"$date":100}}}"#,
            r#"{"d":{"$gte":{"$date":200},"$lt":{"$date":400}}}"#,
            r#"{"d":{"$in":[{"$date":100},{"$date":300}]}}"#,
            r#"{"d":{"$type":"date"}}"#,
            r#"{"d":{"$not":{"$gt":{"$date":150}}}}"#,
            r#"{"d":{"$exists":false}}"#,
        ]
            .iter()
            .map(|text| json_doc(text))
            .collect();
        indexed_equals_scan(&["d"], docs.clone(), filters);

        let (mut plain, mut indexed) = (Collection::new(), Collection::new());
        indexed.index("d");
        for mut doc in docs {
            doc.ensure_id();
            plain.insert(doc.clone()).unwrap();
            indexed.insert(doc).unwrap();
        }
        for direction in [Direction::Ascending, Direction::Descending] {
            for limit in [None, Some(3)] {
                let options = FindOptions {
                    sort: vec![(String::from("d"), direction)],
                    skip: 0,
                    limit,
                };
                let (a, b) = (
                    plain.find(&Document::new(), &options).unwrap(),
                    indexed.find(&Document::new(), &options).unwrap(),
                );
                let key = |docs: &Vec<&Document>|
                    docs
                        .iter()
                        .map(|doc| doc.get_path("d").cloned())
                        .collect::<Vec<_>>();
                // equal values may come in a different order of ids, the values may not
                assert!(key(&a) == key(&b), "{:?} {:?}", limit, direction as u8);
            }
        }
    }

    fn spread() -> (Collection, Collection) {
        let (mut plain, mut indexed) = (Collection::new(), Collection::new());
        for field in ["v", "g", "h"] {
            indexed.index(field);
        }
        for i in 0..1000i64 {
            let pairs = vec![
                ("v", Value::Int((i * 7919) % 1000)),
                ("g", Value::Int(i % 40)),
                ("h", Value::Int(i % 2)),
                ("k", Value::Int(i % 200))
            ];
            let mut doc = Document::from_pairs(pairs);
            doc.ensure_id();
            plain.insert(doc.clone()).unwrap();
            indexed.insert(doc).unwrap();
        }
        (plain, indexed)
    }

    fn by_v(direction: Direction, skip: usize, limit: usize) -> FindOptions {
        FindOptions { sort: vec![(String::from("v"), direction)], skip, limit: Some(limit) }
    }

    #[test]
    fn candidates_a_sorted_index_and_a_limit_give_what_a_scan_gives() {
        let (plain, indexed) = spread();
        let mut both = eq("g", Value::Int(3));
        both.fields.insert("h", Value::Int(1));
        let filters = [
            eq("g", Value::Int(3)),
            eq("h", Value::Int(0)),
            both,
            eq("g", Value::Document(eq("$lt", Value::Int(5)))),
            eq("v", Value::Document(eq("$gte", Value::Int(500)))),
        ];
        for filter in &filters {
            for direction in [Direction::Ascending, Direction::Descending] {
                for (skip, limit) in [
                    (0, 10),
                    (7, 10),
                    (0, 1),
                    (20, 1000),
                ] {
                    let options = by_v(direction, skip, limit);
                    assert_eq!(
                        in_order(&plain, filter, &options),
                        in_order(&indexed, filter, &options),
                        "{:?} {} {}",
                        direction,
                        skip,
                        limit
                    );
                }
            }
        }

        let options = by_v(Direction::Ascending, 0, 10);
        assert!(indexed.find_in_index_order(&filters[0], &options).unwrap().is_none());
        assert!(indexed.find_in_index_order(&filters[1], &options).unwrap().is_some());
    }

    #[test]
    fn a_skip_past_the_matches_is_nothing_when_the_index_is_walked() {
        let (plain, indexed) = spread();
        let five = eq("k", Value::Int(0));
        for skip in [3, 4, 5, 6, 5000] {
            let options = by_v(Direction::Descending, skip, 10);
            let walked = indexed.find_in_index_order(&five, &options).unwrap().unwrap();
            assert_eq!(walked.len(), (5usize).saturating_sub(skip), "skip {}", skip);
            assert_eq!(in_order(&plain, &five, &options), in_order(&indexed, &five, &options));
        }
        let none = eq("h", Value::Int(9));
        assert!(indexed.find(&none, &by_v(Direction::Ascending, 3, 10)).unwrap().is_empty());
    }

    #[test]
    fn the_index_with_the_fewest_candidates_is_the_one_used() {
        let (_, indexed) = spread();
        for (first, second) in [
            ("h", "v"),
            ("v", "h"),
        ] {
            let mut filter = Document::new();
            for field in [first, second] {
                filter.fields.insert(field, Value::Int(1));
            }
            assert_eq!(plan_field(&indexed.plan(&filter).unwrap()), "v");
        }
        let wide = eq("v", Value::Document(eq("$gte", Value::Int(0))));
        let mut filter = eq("g", Value::Int(2));
        filter.fields.insert("v", wide.fields["v"].clone());
        assert_eq!(plan_field(&indexed.plan(&filter).unwrap()), "g");
        assert_eq!(indexed.candidates(&filter).unwrap().count(), 25);
    }

    #[test]
    fn a_limit_stops_the_candidates_early_and_a_count_sees_all_of_them() {
        let (plain, indexed) = spread();
        let half = eq("h", Value::Int(1));
        let options = FindOptions { limit: Some(3), ..FindOptions::default() };
        assert_eq!(indexed.find(&half, &options).unwrap().len(), 3);
        assert_eq!(indexed.count(&half).unwrap(), 500);
        assert_eq!(plain.count(&half).unwrap(), 500);
        let mut narrow = half.clone();
        narrow.fields.insert("g", Value::Int(1));
        assert_eq!(indexed.count(&narrow).unwrap(), 25);
        assert!(indexed.count(&eq("$nope", Value::Int(1))).is_err());
    }

    #[test]
    fn deleting_most_documents_gives_the_room_back() {
        let (_, mut c) = spread();
        let before = c.docs.capacity();
        for i in 0..1000i64 {
            c.insert(
                Document::from_pairs(vec![("v", Value::Int(i)), ("g", Value::Int(i % 40))])
            ).unwrap();
        }
        let big = c.docs.capacity();
        assert!(big > before);

        let keep = eq("v", Value::Document(eq("$gte", Value::Int(10))));
        c.delete_many(&keep, None).unwrap();
        assert!(c.len() < 40);
        assert!(c.docs.capacity() < big / 4, "{} of {}", c.docs.capacity(), big);
        assert_eq!(
            c
                .find(&eq("v", Value::Int(3)), &FindOptions::default())
                .unwrap()
                .len(),
            2
        );
    }

    fn names(fields: &[&str]) -> Vec<String> {
        fields
            .iter()
            .map(|field| field.to_string())
            .collect()
    }

    fn ab(a: Value, b: Value, n: i64) -> Document {
        Document::from_pairs(vec![("a", a), ("b", b), ("n", Value::Int(n))])
    }

    fn found(c: &Collection, filter: &Document, options: &FindOptions) -> Vec<String> {
        c.find(filter, options)
            .unwrap()
            .iter()
            .map(|doc| doc.id_field("_id").unwrap().to_string())
            .collect()
    }

    fn pairs_of_every_kind() -> Vec<Document> {
        let values = [
            Value::Null,
            Value::Int(1),
            Value::Float(1.0),
            Value::Int(2),
            Value::Float(-0.5),
            Value::Int(9007199254740992),
            Value::Int(9007199254740993),
            Value::Float(9007199254740992.0),
            s("x"),
            s("x\0y"),
            s("y"),
            s(""),
            Value::Bool(true),
            Value::Date(5),
            Value::Document(eq("k", Value::Int(1))),
        ];
        let mut docs = Vec::new();
        for (i, a) in values.iter().enumerate() {
            for (j, b) in values.iter().enumerate() {
                let mut doc = ab(a.clone(), b.clone(), (i * 100 + j) as i64);
                doc.ensure_id();
                docs.push(doc);
            }
        }
        let mut only_a = Document::from_pairs(vec![("a", Value::Int(1)), ("n", Value::Int(-1))]);
        only_a.ensure_id();
        let mut nothing = Document::from_pairs(vec![("n", Value::Int(-2))]);
        nothing.ensure_id();
        docs.push(only_a);
        docs.push(nothing);
        docs
    }

    fn range(ops: Vec<(&str, Value)>) -> Value {
        Value::Document(Document::from_pairs(ops))
    }

    #[test]
    fn a_compound_index_gives_the_same_answers_as_a_scan() {
        let mut plain = Collection::new();
        let mut indexed = Collection::new();
        for doc in pairs_of_every_kind() {
            plain.insert(doc.clone()).unwrap();
            indexed.insert(doc).unwrap();
        }
        indexed.create_index(&names(&["a", "b"]), false).unwrap();

        let both = |a: Value, b: Value| Document::from_pairs(vec![("a", a), ("b", b)]);
        let mut filters = vec![
            Document::new(),
            eq("a", Value::Int(1)),
            eq("a", Value::Float(1.0)),
            eq("a", Value::Null),
            eq("a", s("x")),
            eq("a", s("x\0y")),
            eq("a", Value::Int(9007199254740993)),
            eq("a", Value::Float(9007199254740992.0)),
            eq("a", Value::Document(eq("k", Value::Float(1.0)))),
            eq("a", Value::Array(vec![])),
            eq("b", Value::Int(1)),
            both(Value::Int(1), Value::Int(2)),
            both(Value::Int(1), Value::Null),
            both(Value::Null, Value::Null),
            both(s("x"), s("y")),
            both(Value::Int(9007199254740992), Value::Int(9007199254740993)),
            both(Value::Int(1), range(vec![("$gt", Value::Int(1))])),
            both(Value::Int(1), range(vec![("$gte", Value::Int(1)), ("$lt", Value::Int(2))])),
            both(Value::Int(1), range(vec![("$lt", s("x"))])),
            both(s("x"), range(vec![("$gte", s("x")), ("$lte", s("x\0y"))])),
            both(Value::Int(1), range(vec![("$gt", Value::Int(5)), ("$lt", Value::Int(0))])),
            both(Value::Int(1), range(vec![("$gt", Value::Int(0)), ("$lt", s("z"))])),
            both(Value::Int(1), range(vec![("$gt", Value::Null)])),
            both(Value::Int(1), range(vec![("$gt", Value::Float(f64::NAN))])),
            both(Value::Int(1), range(vec![("$gte", Value::Bool(false))])),
            both(Value::Int(1), range(vec![("$gte", Value::Date(1))])),
            both(Value::Int(1), range(vec![("$ne", Value::Int(2))])),
            both(Value::Int(1), range(vec![("$in", Value::Array(vec![Value::Int(1)]))])),
            eq("a", range(vec![("$gt", Value::Int(0))])),
            eq("a", range(vec![("$gte", Value::Int(9007199254740993))])),
            eq("a", range(vec![("$lt", Value::Int(9007199254740993))])),
            eq("a", range(vec![("$gt", s("")), ("$lte", s("x"))])),
            eq("a", range(vec![("$gte", Value::Date(5))])),
            eq("a", range(vec![("$gt", Value::Float(f64::NEG_INFINITY))])),
            eq("a", range(vec![("$in", Value::Array(vec![Value::Int(1), s("x")]))]))
        ];
        let mut with_n = both(Value::Int(1), range(vec![("$gt", Value::Null)]));
        with_n.fields.insert("n", gt(100));
        filters.push(with_n);

        for filter in &filters {
            let options = FindOptions::default();
            assert_eq!(
                ids(plain.find(filter, &options).unwrap()),
                ids(indexed.find(filter, &options).unwrap())
            );
            assert_eq!(plain.count(filter).unwrap(), indexed.count(filter).unwrap());
        }
        assert!(indexed.candidates(&eq("a", Value::Int(1))).is_some());
        assert!(indexed.candidates(&eq("b", Value::Int(1))).is_none());
        assert!(indexed.candidates(&eq("a", Value::Array(vec![]))).is_none());
    }

    #[test]
    fn a_regex_condition_is_not_an_equality_key_on_a_compound_index() {
        let mut plain = Collection::new();
        let mut indexed = Collection::new();
        for (a, name) in [(1, "abc"), (1, "xyz"), (2, "abd"), (1, "abz")] {
            let doc = Document::from_pairs(vec![("a", Value::Int(a)), ("name", s(name))]);
            plain.insert(doc.clone()).unwrap();
            indexed.insert(doc).unwrap();
        }
        indexed.create_index(&names(&["a", "name"]), false).unwrap();
        let found = |collection: &Collection, filter: &Document| {
            let mut found: Vec<String> = collection
                .find(filter, &FindOptions::default())
                .unwrap()
                .into_iter()
                .filter_map(|doc| {
                    match doc.fields.get("name") {
                        Some(Value::String(name)) => Some(name.clone()),
                        _ => None,
                    }
                })
                .collect();
            found.sort();
            found
        };

        let starts = Value::regex("^ab", "").unwrap();
        let filter = Document::from_pairs(vec![("a", Value::Int(1)), ("name", starts)]);
        let expected = found(&plain, &filter);
        assert_eq!(expected.len(), 2);
        assert_eq!(found(&indexed, &filter), expected);
        assert_eq!(indexed.count(&filter).unwrap(), 2);
    }

    #[test]
    fn a_sort_through_a_compound_index_gives_what_a_sort_gives() {
        let mut plain = Collection::new();
        let mut indexed = Collection::new();
        for doc in pairs_of_every_kind() {
            let has_document = |name: &str|
                matches!(doc.fields.get(name), Some(Value::Document(_)));
            if has_document("a") || has_document("b") {
                continue;
            }
            plain.insert(doc.clone()).unwrap();
            indexed.insert(doc).unwrap();
        }
        indexed.create_index(&names(&["a", "b"]), false).unwrap();

        let sorted = |fields: &[&str], way: Direction, skip: usize, limit: usize| FindOptions {
            sort: fields
                .iter()
                .map(|field| (field.to_string(), way))
                .collect(),
            skip,
            limit: Some(limit),
        };
        let mut a_one = eq("a", Value::Int(1));
        a_one.fields.insert("n", gt(-5));
        let filters = vec![
            Document::new(),
            eq("a", Value::Int(1)),
            eq("a", s("x")),
            eq("a", Value::Null),
            eq("a", Value::Int(7)),
            a_one,
            eq("a", range(vec![("$gt", Value::Int(0))]))
        ];
        for filter in &filters {
            for way in [Direction::Ascending, Direction::Descending] {
                for (skip, limit) in [
                    (0, 1),
                    (0, 2),
                    (3, 2),
                    (0, 5),
                    (3, 4),
                    (0, 1000),
                    (200, 7),
                    (0, 0),
                ] {
                    for fields in [&["a", "b"][..], &["b"][..]] {
                        let options = sorted(fields, way, skip, limit);
                        assert_eq!(
                            found(&plain, filter, &options),
                            found(&indexed, filter, &options),
                            "{:?} {:?}",
                            fields,
                            way
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_small_page_of_a_big_group_is_read_off_the_compound_index() {
        let mut c = Collection::new();
        c.create_index(&names(&["a", "b"]), false).unwrap();
        for n in 0..1000 {
            c.insert(ab(Value::Int(n % 2), Value::Int((n / 2) % 7), n)).unwrap();
        }
        let options = |fields: &[&str]| FindOptions {
            sort: fields
                .iter()
                .map(|field| (field.to_string(), Direction::Descending))
                .collect(),
            limit: Some(5),
            ..FindOptions::default()
        };
        let filter = eq("a", Value::Int(1));
        let compiled = Filter::compile(&filter).unwrap();
        let plan = c.plan(&filter);
        let walked = c.walk_compound(&compiled, &filter, &options(&["b"]), plan.as_ref()).unwrap();
        assert_eq!(walked.len(), 5);
        assert!(walked.iter().all(|doc| doc.fields.get("b") == Some(&Value::Int(6))));
        assert!(
            c.walk_compound(&compiled, &filter, &options(&["a", "b"]), plan.as_ref()).is_none()
        );
        assert!(c.walk_compound(&compiled, &filter, &options(&["n"]), plan.as_ref()).is_none());

        let mut with_n = filter.clone();
        with_n.fields.insert("n", gt(900));
        let page = c.find(&with_n, &options(&["b"])).unwrap();
        assert_eq!(page.len(), 5);
        assert!(page.iter().all(|doc| doc.fields.get("b") == Some(&Value::Int(6))));
    }

    #[test]
    fn a_compound_index_over_an_array_finds_each_document_once() {
        let mut plain = Collection::new();
        let mut indexed = Collection::new();
        let tags = |items: Vec<Value>| Value::Array(items);
        let docs = vec![
            ab(Value::Int(1), tags(vec![s("x"), s("y"), s("x")]), 1),
            ab(Value::Int(1), tags(vec![s("y")]), 2),
            ab(Value::Int(2), tags(vec![s("x")]), 3),
            ab(Value::Int(1), tags(vec![]), 4),
            ab(Value::Int(1), s("x"), 5),
            ab(tags(vec![Value::Int(1), Value::Int(9)]), s("y"), 6),
            ab(Value::Int(1), Value::Null, 7)
        ];
        for mut doc in docs {
            doc.ensure_id();
            plain.insert(doc.clone()).unwrap();
            indexed.insert(doc).unwrap();
        }
        indexed.create_index(&names(&["a", "b"]), false).unwrap();

        let a_one = |b: Value| Document::from_pairs(vec![("a", Value::Int(1)), ("b", b)]);
        let filters = vec![
            eq("a", Value::Int(1)),
            eq("a", Value::Int(9)),
            a_one(s("x")),
            a_one(s("y")),
            a_one(range(vec![("$gte", s("x"))])),
            a_one(range(vec![("$gt", s("a")), ("$lt", s("b"))])),
            eq("a", range(vec![("$gt", Value::Int(1)), ("$lt", Value::Int(5))])),
            eq("a", range(vec![("$gt", Value::Int(2)), ("$lt", Value::Int(5))]))
        ];
        for filter in &filters {
            let options = FindOptions::default();
            assert_eq!(
                ids(plain.find(filter, &options).unwrap()),
                ids(indexed.find(filter, &options).unwrap())
            );
        }
        let by_b = FindOptions {
            sort: vec![(String::from("b"), Direction::Ascending)],
            limit: Some(3),
            ..FindOptions::default()
        };
        assert_eq!(
            found(&plain, &eq("a", Value::Int(1)), &by_b),
            found(&indexed, &eq("a", Value::Int(1)), &by_b)
        );
    }

    #[test]
    fn a_compound_index_refuses_two_arrays_in_one_document() {
        let mut c = Collection::new();
        let list = |n: i64| Value::Array(vec![Value::Int(n)]);
        c.insert(ab(list(1), Value::Int(1), 1)).unwrap();
        c.insert(ab(Value::Int(1), list(2), 2)).unwrap();
        c.insert(ab(list(1), list(2), 3)).unwrap();
        assert!(c.create_index(&names(&["a", "b"]), false).is_err());
        assert!(c.create_index(&names(&["n", "b"]), false).unwrap());
        assert_eq!(c.index_count(), 1);

        let mut c = Collection::new();
        c.create_index(&names(&["a", "b"]), false).unwrap();
        c.insert(ab(list(1), Value::Int(1), 1)).unwrap();
        let error = c.insert(ab(list(1), list(2), 2)).unwrap_err();
        assert!(error.message().contains("parallel arrays"));
        assert_eq!(c.len(), 1);

        let set_b = Document::from_pairs(vec![("$set", Value::Document(eq("b", list(3))))]);
        assert!(c.update(&Document::new(), &set_b, None).is_err());
        let found = c.find(&eq("b", Value::Int(1)), &FindOptions::default()).unwrap();
        assert_eq!(found.len(), 1);
    }

    fn unique(c: &mut Collection, fields: &[&str]) {
        assert!(c.create_index(&names(fields), true).unwrap());
    }

    fn taken(result: Result<ObjectId, Error>) -> bool {
        matches!(result, Err(Error::DuplicateKey(_)))
    }

    fn taken_update(result: Result<Vec<ObjectId>, Error>) -> bool {
        matches!(result, Err(Error::DuplicateKey(_)))
    }

    fn set(name: &str, value: Value) -> Document {
        Document::from_pairs(vec![("$set", Value::Document(eq(name, value)))])
    }

    #[test]
    fn a_unique_index_refuses_a_second_document_with_the_key() {
        let mut c = Collection::new();
        unique(&mut c, &["email"]);
        c.insert(eq("email", s("a@x"))).unwrap();
        c.insert(eq("email", s("b@x"))).unwrap();
        assert!(taken(c.insert(eq("email", s("a@x")))));
        assert_eq!(c.len(), 2);

        c.insert(eq("email", Value::Int(1))).unwrap();
        assert!(taken(c.insert(eq("email", Value::Float(1.0)))));
        c.insert(eq("email", Value::Document(eq("k", Value::Int(1))))).unwrap();
        assert!(taken(c.insert(eq("email", Value::Document(eq("k", Value::Float(1.0)))))));
        c.insert(eq("email", Value::Int(9007199254740992))).unwrap();
        c.insert(eq("email", Value::Int(9007199254740993))).unwrap();
        assert!(taken(c.insert(eq("email", Value::Float(9007199254740992.0)))));
        assert_eq!(c.len(), 6);

        let a = c
            .find(&eq("email", s("a@x")), &FindOptions::default())
            .unwrap()[0]
            .id_field("_id")
            .unwrap();
        c.delete(&a);
        c.insert(eq("email", s("a@x"))).unwrap();
    }

    #[test]
    fn a_missing_field_is_one_null_key() {
        let mut c = Collection::new();
        unique(&mut c, &["email"]);
        c.insert(eq("name", s("one"))).unwrap();
        assert!(taken(c.insert(eq("name", s("two")))));
        assert!(taken(c.insert(eq("email", Value::Null))));
        c.insert(eq("email", s("a"))).unwrap();

        let mut c = Collection::new();
        unique(&mut c, &["email"]);
        c.insert(eq("email", Value::Null)).unwrap();
        assert!(taken(c.insert(Document::new())));
    }

    #[test]
    fn a_unique_index_looks_across_documents_and_not_inside_one() {
        let mut c = Collection::new();
        unique(&mut c, &["tags"]);
        let list = |items: &[&str]|
            Value::Array(
                items
                    .iter()
                    .map(|item| s(item))
                    .collect()
            );
        c.insert(eq("tags", list(&["a", "a", "b"]))).unwrap();
        assert!(taken(c.insert(eq("tags", list(&["b", "c"])))));
        assert!(taken(c.insert(eq("tags", s("a")))));
        c.insert(eq("tags", list(&["c"]))).unwrap();
        c.insert(eq("tags", list(&[]))).unwrap();
        assert!(taken(c.insert(eq("tags", list(&[])))));

        let mut c = Collection::new();
        unique(&mut c, &["items.sku"]);
        let item = |sku: &str| Value::Document(eq("sku", s(sku)));
        c.insert(eq("items", Value::Array(vec![item("1"), item("2")]))).unwrap();
        assert!(taken(c.insert(eq("items", Value::Array(vec![item("3"), item("2")])))));
    }

    fn pairs_of_k_and_n(c: &Collection) -> Vec<(i64, i64)> {
        let mut pairs: Vec<(i64, i64)> = c
            .docs()
            .map(|doc| {
                match (doc.fields.get("k"), doc.fields.get("n")) {
                    (Some(Value::Int(k)), Some(Value::Int(n))) => (*k, *n),
                    _ => (0, 0),
                }
            })
            .collect();
        pairs.sort();
        pairs
    }

    #[test]
    fn an_update_that_makes_a_duplicate_changes_nothing() {
        let mut c = Collection::new();
        unique(&mut c, &["k"]);
        c.index("n");
        c.create_index(&names(&["n", "k"]), false).unwrap();
        for n in 1..=4 {
            let doc = Document::from_pairs(vec![("k", Value::Int(n)), ("n", Value::Int(n))]);
            c.insert(doc).unwrap();
        }
        let state = pairs_of_k_and_n(&c);

        let inc = |name: &str|
            Document::from_pairs(vec![("$inc", Value::Document(eq(name, Value::Int(1))))]);
        assert!(taken_update(c.update(&Document::new(), &set("k", Value::Int(1)), None)));
        assert_eq!(pairs_of_k_and_n(&c), state);

        let from_three = Document::from_pairs(vec![("n", gt(2))]);
        assert!(taken_update(c.update(&from_three, &set("k", Value::Int(2)), None)));
        assert_eq!(pairs_of_k_and_n(&c), state);
        for n in 1..=4 {
            let by_k = c.find(&eq("k", Value::Int(n)), &FindOptions::default()).unwrap();
            assert_eq!(by_k.len(), 1);
            let by_n = c.find(&eq("n", Value::Int(n)), &FindOptions::default()).unwrap();
            assert_eq!(by_n.len(), 1);
        }
        let both = Document::from_pairs(vec![("n", Value::Int(1)), ("k", Value::Int(1))]);
        assert!(c.candidates(&both).is_some());
        assert_eq!(c.find(&both, &FindOptions::default()).unwrap().len(), 1);

        assert_eq!(c.update(&Document::new(), &inc("n"), None).unwrap().len(), 4);
        let one = eq("n", Value::Int(2));
        assert_eq!(
            c
                .update(&one, &set("k", Value::Int(5)), None)
                .unwrap()
                .len(),
            1
        );
        assert!(
            c
                .find(&eq("k", Value::Int(1)), &FindOptions::default())
                .unwrap()
                .is_empty()
        );
        assert!(taken_update(c.update(&eq("n", Value::Int(3)), &set("k", Value::Int(5)), None)));
    }

    #[test]
    fn a_unique_index_cannot_be_made_over_duplicates() {
        let mut c = Collection::new();
        c.insert(eq("k", Value::Int(1))).unwrap();
        c.insert(eq("k", Value::Int(1))).unwrap();
        assert!(matches!(c.create_index(&names(&["k"]), true), Err(Error::DuplicateKey(_))));
        assert_eq!(c.index_count(), 0);
        assert!(c.insert(eq("k", Value::Int(1))).is_ok());

        assert!(matches!(c.create_index(&names(&["k", "n"]), true), Err(Error::DuplicateKey(_))));
        assert!(matches!(c.create_index(&names(&["n"]), true), Err(Error::DuplicateKey(_))));
        assert_eq!(c.index_count(), 0);
        assert!(c.create_index(&names(&["k", "_id"]), true).unwrap());
    }

    #[test]
    fn a_unique_compound_index_looks_at_all_the_fields() {
        let mut c = Collection::new();
        unique(&mut c, &["a", "b"]);
        c.insert(ab(Value::Int(1), Value::Int(1), 1)).unwrap();
        c.insert(ab(Value::Int(1), Value::Int(2), 2)).unwrap();
        c.insert(ab(Value::Int(2), Value::Int(1), 3)).unwrap();
        assert!(taken(c.insert(ab(Value::Int(1), Value::Float(2.0), 4))));
        c.insert(Document::from_pairs(vec![("a", Value::Int(1))])).unwrap();
        let null_b = Document::from_pairs(vec![("a", Value::Int(1)), ("b", Value::Null)]);
        assert!(taken(c.insert(null_b)));
        assert!(taken(c.insert(ab(Value::Int(1), Value::Int(1), 5))));

        assert!(taken_update(c.update(&eq("n", Value::Int(2)), &set("b", Value::Int(1)), None)));
        assert_eq!(
            c
                .update(&eq("n", Value::Int(2)), &set("b", Value::Int(3)), None)
                .unwrap()
                .len(),
            1
        );
        c.insert(ab(Value::Int(1), Value::Int(2), 6)).unwrap();
    }

    #[test]
    fn the_same_fields_with_another_unique_setting_is_an_error() {
        let mut c = Collection::new();
        assert!(c.create_index(&names(&["a"]), false).unwrap());
        assert!(!c.create_index(&names(&["a"]), false).unwrap());
        assert!(c.create_index(&names(&["a"]), true).is_err());
        assert!(c.create_index(&names(&["a", "b"]), true).unwrap());
        assert!(!c.create_index(&names(&["a", "b"]), true).unwrap());
        assert!(c.create_index(&names(&["a", "b"]), false).is_err());
        assert!(c.create_index(&names(&["b", "a"]), false).unwrap());
        assert_eq!(
            c.index_specs(),
            vec![(names(&["a"]), false), (names(&["a", "b"]), true), (names(&["b", "a"]), false)]
        );
    }

    #[test]
    fn a_dropped_index_is_gone_and_its_constraint_with_it() {
        let mut c = Collection::new();
        unique(&mut c, &["k"]);
        unique(&mut c, &["k", "n"]);
        c.insert(eq("k", Value::Int(1))).unwrap();
        assert!(taken(c.insert(eq("k", Value::Int(1)))));

        assert!(c.drop_index(&names(&["k"])));
        assert!(!c.drop_index(&names(&["k"])));
        assert!(taken(c.insert(eq("k", Value::Int(1)))));
        assert!(c.drop_index(&names(&["k", "n"])));
        c.insert(eq("k", Value::Int(1))).unwrap();
        assert_eq!(c.index_count(), 0);
        assert!(!c.guarded);
    }

    #[test]
    fn replaying_never_refuses_for_a_key() {
        let mut c = Collection::new();
        c.replay_create_index(&names(&["k"]), true).unwrap();
        c.replay_create_index(&names(&["k", "n"]), true).unwrap();
        c.replay_insert(eq("k", Value::Int(1))).unwrap();
        c.replay_insert(eq("k", Value::Int(1))).unwrap();
        assert_eq!(c.len(), 2);
        c.replay_update(&Document::new(), &set("k", Value::Int(2)), None).unwrap();
        assert_eq!(
            c
                .find(&eq("k", Value::Int(2)), &FindOptions::default())
                .unwrap()
                .len(),
            2
        );
        assert!(taken(c.insert(eq("k", Value::Int(2)))));

        let mut c = Collection::new();
        c.insert(eq("k", Value::Int(1))).unwrap();
        c.insert(eq("k", Value::Int(1))).unwrap();
        assert!(c.replay_create_index(&names(&["k"]), true).unwrap());
        assert!(c.replay_create_index(&names(&["k", "n"]), true).unwrap());
    }

    #[test]
    fn the_plan_uses_a_compound_index_when_it_beats_the_single_ones() {
        let mut c = Collection::new();
        for n in 0..2000 {
            c.insert(ab(Value::Int(n % 4), Value::Int(n % 50), n)).unwrap();
        }
        c.index("a");
        c.index("n");
        c.create_index(&names(&["a", "b"]), false).unwrap();
        let which = |filter: &Document| {
            match c.plan(filter) {
                Some(Plan::Field { field, .. }) => field.to_string(),
                Some(Plan::Compound { .. }) => String::from("a, b"),
                None => String::from("none"),
            }
        };

        assert_eq!(which(&eq("a", Value::Int(1))), "a");
        let both = Document::from_pairs(vec![("a", Value::Int(1)), ("b", Value::Int(1))]);
        assert_eq!(which(&both), "a, b");
        let mut with_n = both.clone();
        with_n.fields.insert("n", Value::Int(1));
        assert_eq!(which(&with_n), "n");
        let in_range = Document::from_pairs(vec![("a", Value::Int(1)), ("b", gt(40))]);
        assert_eq!(which(&in_range), "a, b");
        assert_eq!(which(&eq("b", Value::Int(2))), "none");
    }
}
