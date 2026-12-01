use std::collections::{ HashMap, HashSet };

use super::index::{ Found, Index };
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

pub struct Collection {
    docs: HashMap<ObjectId, Document>,
    indexes: HashMap<String, Index>,
    names: HashSet<Name>,
}

impl Collection {
    pub fn new() -> Self {
        Collection { docs: HashMap::new(), indexes: HashMap::new(), names: HashSet::new() }
    }

    pub fn insert(&mut self, mut doc: Document) -> Result<ObjectId, Error> {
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
        for index in self.indexes.values_mut() {
            index.add(id, &doc);
        }
        self.docs.insert(id, doc);
        Ok(id)
    }

    pub fn get(&self, id: &ObjectId) -> Option<&Document> {
        self.docs.get(id)
    }

    pub fn delete(&mut self, id: &ObjectId) -> Option<Document> {
        let doc = self.docs.remove(id)?;
        for index in self.indexes.values_mut() {
            index.remove(id, &doc);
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

    // false if the field already had an index
    pub fn create_index(&mut self, field: &str) -> bool {
        if self.indexes.contains_key(field) {
            return false;
        }

        let mut index = Index::new(field);
        for (id, doc) in &self.docs {
            index.add(*id, doc);
        }
        self.indexes.insert(field.to_string(), index);
        true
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
        let candidates = plan.and_then(|plan| self.estimate(plan.field, plan.condition));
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
        validate_update(update)?;
        let mut changed = Vec::new();
        for (id, doc) in self.matching(filter, limit)? {
            let mut new_doc = doc.clone();
            apply_validated(&mut new_doc, update, filter)?;
            changed.push((*id, new_doc));
        }

        let mut ids = Vec::with_capacity(changed.len());
        for (id, mut new_doc) in changed {
            new_doc.fields.share_names(&mut self.names, NAMES_MAX);
            if let Some(slot) = self.docs.get_mut(&id) {
                let old = std::mem::replace(slot, new_doc);
                for index in self.indexes.values_mut() {
                    index.update(&id, &old, slot);
                }
            }
            ids.push(id);
        }
        Ok(ids)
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
    pub fn replace(&mut self, id: &ObjectId, mut doc: Document) -> bool {
        doc.fields.share_names(&mut self.names, NAMES_MAX);
        let Some(slot) = self.docs.get_mut(id) else {
            return false;
        };
        let old = std::mem::replace(slot, doc);
        for index in self.indexes.values_mut() {
            index.update(id, &old, slot);
        }
        true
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
        self.docs.is_empty() && self.indexes.is_empty()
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
        let mut usable = filter.fields.iter().filter(|(name, _)| self.can_answer(name));
        let (field, condition) = usable.next()?;
        let Some(second) = usable.next() else {
            return Some(Plan { field, condition });
        };

        let mut best = None;
        let mut best_size = usize::MAX;
        for (field, condition) in [(field, condition), second].into_iter().chain(usable) {
            if let Some(size) = self.estimate(field, condition) {
                if size < best_size {
                    best = Some(Plan { field, condition });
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
        let (field, condition) = (plan.field, plan.condition);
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

struct Plan<'a> {
    field: &'a str,
    condition: &'a Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::find::Direction;

    impl Collection {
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
        indexed.create_index("age");
        indexed.create_index("name");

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
        c.create_index("name");

        assert!(c.candidates(&eq("name", s("Sam"))).is_some());
        assert!(
            c
                .candidates(&eq("name", Value::Document(eq("$in", Value::Array(vec![s("Sam")])))))
                .is_some()
        );
        assert!(c.candidates(&eq("age", Value::Int(25))).is_none());

        c.create_index("age");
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
        c.create_index("age");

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
        assert!(c.create_index("name"));
        assert!(!c.create_index("name"));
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
        c.create_index("name");
        let mut filter = eq("name", s("nobody"));
        filter.fields.insert(String::from("$nope"), Value::Int(1));
        assert!(c.find(&filter, &FindOptions::default()).is_err());
        assert!(c.update(&filter, &inc_age(), None).is_err());
    }

    #[test]
    fn count_matches_find() {
        let mut c = people();
        c.create_index("name");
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
        c.create_index("age");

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
        c.create_index("n");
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
        indexed.create_index("address.zip");
        indexed.create_index("address.city.name");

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
        c.create_index("address.zip");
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
        c.create_index("address.zip");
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

    // the same documents with and without an index, arrays left out since the index can't hand them out in order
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
        indexed.create_index("v");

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
        // no limits here, which documents a limit picks differs between the two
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
        c.create_index("v");
        c.create_index("g");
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
            indexed.create_index(field);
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
        // the ones with red in the array more than once, and the plain "red" one, count once each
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
        c.create_index("tags");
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
        indexed.create_index("v");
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
            indexed.create_index(field);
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
        // "1" is below "a", and "b" is above "ab", so [ "1", "b" ] meets both
        let doc = eq("arr", list(vec![s("1"), s("b")]));
        let both = Value::Document(Document::from_pairs(vec![("$gt", s("ab")), ("$lte", s("a"))]));
        let scalar = eq("arr", s("b"));
        let filter = eq("arr", both);

        indexed_equals_scan(&["arr"], vec![doc.clone(), scalar.clone()], vec![filter.clone()]);
        let mut c = Collection::new();
        c.create_index("arr");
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
            indexed.create_index(field);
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
        indexed.create_index("d");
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
            indexed.create_index(field);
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
            assert_eq!(indexed.plan(&filter).unwrap().field, "v");
        }
        let wide = eq("v", Value::Document(eq("$gte", Value::Int(0))));
        let mut filter = eq("g", Value::Int(2));
        filter.fields.insert("v", wide.fields["v"].clone());
        assert_eq!(indexed.plan(&filter).unwrap().field, "g");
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
}
