use std::cmp::Ordering;

use crate::document::document::Document;
use crate::document::object_id::ObjectId;
use crate::document::value::Value;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Direction {
    Ascending,
    Descending,
}

#[derive(Default)]
pub struct FindOptions {
    pub sort: Vec<(String, Direction)>,
    pub skip: usize,
    pub limit: Option<usize>,
}

impl FindOptions {
    // How many matches the search has to find. With a sort every match is needed.
    pub fn needed(&self) -> Option<usize> {
        if self.sort.is_empty() {
            self.limit.map(|limit| self.skip.saturating_add(limit))
        } else {
            None
        }
    }
}

static NULL: Value = Value::Null;

type Found<'a> = (&'a ObjectId, &'a Document);

// Sorts, then skips and limits. Equal documents go by id, so the same query
// gives the same order, and pages of a sorted result don't overlap.
pub fn arrange<'a>(mut found: Vec<Found<'a>>, options: &FindOptions) -> Vec<&'a Document> {
    if !options.sort.is_empty() {
        let order = |a: &Found, b: &Found| compare(a, b, &options.sort);

        // Only the first skip + limit are needed, so find those before sorting them.
        if let Some(keep) = options.limit.map(|limit| options.skip.saturating_add(limit)) {
            if keep < found.len() {
                found.select_nth_unstable_by(keep, order);
                found.truncate(keep);
            }
        }
        found.sort_by(order);
    }

    found
        .into_iter()
        .skip(options.skip)
        .take(options.limit.unwrap_or(usize::MAX))
        .map(|(_, doc)| doc)
        .collect()
}

fn compare(a: &Found, b: &Found, sort: &[(String, Direction)]) -> Ordering {
    for (field, direction) in sort {
        // a missing field sorts as null
        let x = a.1.get_path(field).unwrap_or(&NULL);
        let y = b.1.get_path(field).unwrap_or(&NULL);
        let order = match direction {
            Direction::Ascending => x.sort_cmp(y),
            Direction::Descending => y.sort_cmp(x),
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    a.0.cmp(b.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(age: Option<i64>, name: &str) -> (ObjectId, Document) {
        let mut pairs = vec![("name", Value::String(name.to_string()))];
        if let Some(age) = age {
            pairs.push(("age", Value::Int(age)));
        }
        (ObjectId::new(), Document::from_pairs(pairs))
    }

    fn names<'a>(found: &[&'a Document]) -> Vec<&'a str> {
        found
            .iter()
            .map(|d| {
                match d.fields.get("name") {
                    Some(Value::String(s)) => s.as_str(),
                    _ => "?",
                }
            })
            .collect()
    }

    fn people() -> Vec<(ObjectId, Document)> {
        vec![
            doc(Some(30), "c"),
            doc(Some(10), "a"),
            doc(None, "x"),
            doc(Some(20), "b"),
            doc(Some(20), "b2")
        ]
    }

    fn run(
        people: &[(ObjectId, Document)],
        sort: Vec<(&str, Direction)>,
        skip: usize,
        limit: Option<usize>
    ) -> Vec<String> {
        let options = FindOptions {
            sort: sort
                .into_iter()
                .map(|(f, d)| (f.to_string(), d))
                .collect(),
            skip,
            limit,
        };
        let found = people
            .iter()
            .map(|(id, doc)| (id, doc))
            .collect();
        names(&arrange(found, &options))
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    #[test]
    fn sorts_ascending_and_descending() {
        let p = people();
        let asc = run(&p, vec![("age", Direction::Ascending)], 0, None);
        // x has no age, so it counts as null and comes first, and equal ages go by id
        assert_eq!(asc[..3], ["x", "a", "b"]);
        assert_eq!(asc[3], "b2");
        assert_eq!(asc[4], "c");

        let desc = run(&p, vec![("age", Direction::Descending)], 0, None);
        assert_eq!(desc[0], "c");
        assert_eq!(desc[4], "x");
    }

    #[test]
    fn sorts_on_several_fields() {
        let p = people();
        let order = run(
            &p,
            vec![("age", Direction::Descending), ("name", Direction::Descending)],
            0,
            None
        );
        assert_eq!(order, ["c", "b2", "b", "a", "x"]);
    }

    #[test]
    fn skip_and_limit_pick_a_window() {
        let p = people();
        let sort = || vec![("name", Direction::Ascending)];
        assert_eq!(run(&p, sort(), 0, Some(2)), ["a", "b"]);
        assert_eq!(run(&p, sort(), 2, Some(2)), ["b2", "c"]);
        assert_eq!(run(&p, sort(), 4, Some(2)), ["x"]);
        assert_eq!(run(&p, sort(), 5, Some(2)), Vec::<String>::new());
        assert_eq!(run(&p, sort(), 3, None), ["c", "x"]);
        assert_eq!(run(&p, sort(), 0, Some(1000)).len(), 5);
        assert_eq!(run(&p, sort(), usize::MAX, Some(usize::MAX)).len(), 0);
    }

    #[test]
    fn without_a_sort_skip_and_limit_still_apply() {
        let p = people();
        assert_eq!(run(&p, vec![], 0, Some(2)).len(), 2);
        assert_eq!(run(&p, vec![], 3, Some(10)).len(), 2);
        assert_eq!(run(&p, vec![], 5, None).len(), 0);
    }

    #[test]
    fn pages_cover_everything_once() {
        let p: Vec<_> = (0..57).map(|i| doc(Some(i % 7), &format!("n{}", i))).collect();
        let whole = run(&p, vec![("age", Direction::Ascending)], 0, None);

        let mut paged = Vec::new();
        for page in 0..12 {
            paged.extend(run(&p, vec![("age", Direction::Ascending)], page * 5, Some(5)));
        }
        assert_eq!(paged, whole);
    }

    #[test]
    fn a_limited_sort_equals_the_start_of_a_full_sort() {
        let p: Vec<_> = (0..40).map(|i| doc(Some((i * 7) % 11), &format!("n{}", i))).collect();
        for direction in [Direction::Ascending, Direction::Descending] {
            let whole = run(&p, vec![("age", direction)], 0, None);
            for skip in [0, 1, 5, 39, 40, 41] {
                for limit in [1, 2, 7, 39, 40, 100] {
                    let part = run(&p, vec![("age", direction)], skip, Some(limit));
                    let expected: Vec<_> = whole.iter().skip(skip).take(limit).cloned().collect();
                    assert_eq!(part, expected, "skip {} limit {}", skip, limit);
                }
            }
        }
    }

    #[test]
    fn needed_only_counts_when_nothing_is_sorted() {
        let plain = FindOptions { skip: 2, limit: Some(3), ..FindOptions::default() };
        assert_eq!(plain.needed(), Some(5));
        assert_eq!(FindOptions::default().needed(), None);
        let big = FindOptions { skip: usize::MAX, limit: Some(5), ..FindOptions::default() };
        assert_eq!(big.needed(), Some(usize::MAX));

        let sorted = FindOptions {
            sort: vec![(String::from("a"), Direction::Ascending)],
            limit: Some(1),
            ..FindOptions::default()
        };
        assert_eq!(sorted.needed(), None);
    }

    #[test]
    fn sorts_on_a_path() {
        let nested = |zip: Option<i64>, name: &str| {
            let mut doc = Document::from_pairs(vec![("name", Value::String(name.to_string()))]);
            if let Some(zip) = zip {
                doc.set_path("address.zip", Value::Int(zip)).unwrap();
            }
            (ObjectId::new(), doc)
        };
        let p = vec![
            nested(Some(30), "c"),
            nested(Some(10), "a"),
            nested(None, "x"),
            nested(Some(20), "b")
        ];
        assert_eq!(run(&p, vec![("address.zip", Direction::Ascending)], 0, None), [
            "x",
            "a",
            "b",
            "c",
        ]);
        assert_eq!(run(&p, vec![("address.zip", Direction::Descending)], 0, None), [
            "c",
            "b",
            "a",
            "x",
        ]);
    }
}
