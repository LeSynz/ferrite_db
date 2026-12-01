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
    // with a sort every match is needed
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

// equal documents go by id, so pages of a sorted result don't overlap
pub fn arrange<'a>(found: Vec<Found<'a>>, options: &FindOptions) -> Vec<&'a Document> {
    if options.sort.is_empty() {
        return found
            .into_iter()
            .skip(options.skip)
            .take(options.limit.unwrap_or(usize::MAX))
            .map(|(_, doc)| doc)
            .collect();
    }

    // a key per sort field of each document in `found`, worked out once and not at every comparison
    let width = options.sort.len();
    let mut keys = Vec::with_capacity(found.len() * width);
    for (_, doc) in &found {
        for (field, direction) in &options.sort {
            keys.push(sort_key(doc, field, *direction == Direction::Descending));
        }
    }
    let order = |a: &usize, b: &usize| compare(*a, *b, &found, &keys, &options.sort);

    let mut rows: Vec<usize> = (0..found.len()).collect();
    // only the first skip + limit are needed, so pick those before sorting
    if let Some(keep) = options.limit.map(|limit| options.skip.saturating_add(limit)) {
        if keep < rows.len() {
            rows.select_nth_unstable_by(keep, order);
            rows.truncate(keep);
        }
    }
    rows.sort_by(order);

    rows.into_iter()
        .skip(options.skip)
        .take(options.limit.unwrap_or(usize::MAX))
        .map(|row| found[row].1)
        .collect()
}

fn compare(
    a: usize,
    b: usize,
    found: &[Found],
    keys: &[Option<&Value>],
    sort: &[(String, Direction)]
) -> Ordering {
    let width = sort.len();
    for (i, (_, direction)) in sort.iter().enumerate() {
        let (x, y) = (keys[a * width + i], keys[b * width + i]);
        let order = match direction {
            Direction::Ascending => key_cmp(x, y),
            Direction::Descending => key_cmp(y, x),
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    found[a].0.cmp(found[b].0)
}

// the smallest value the path leads to going up, the largest going down, null if there is none
fn sort_key<'a>(doc: &'a Document, path: &str, descending: bool) -> Option<&'a Value> {
    let mut parts = path.split('.');
    let mut current = parts.next().and_then(|first| doc.fields.get(first));
    for part in parts {
        match current {
            Some(Value::Document(inner)) => {
                current = inner.fields.get(part);
            }
            // an array on the way, which `resolve` goes through
            Some(_) => {
                return pick(&doc.resolve(path), descending);
            }
            None => {
                break;
            }
        }
    }
    match current {
        Some(value) => value.sort_key(descending),
        None => Some(&NULL),
    }
}

fn pick<'a>(values: &[&'a Value], descending: bool) -> Option<&'a Value> {
    if values.is_empty() {
        return Some(&NULL);
    }
    let keys = values.iter().map(|value| value.sort_key(descending));
    let best = if descending {
        keys.max_by(|x, y| key_cmp(*x, *y))
    } else {
        keys.min_by(|x, y| key_cmp(*x, *y))
    };
    best.flatten()
}

// the key of an empty array is nothing, which is before everything
fn key_cmp(x: Option<&Value>, y: Option<&Value>) -> Ordering {
    match (x, y) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(x), Some(y)) => x.sort_cmp(y),
    }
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

    fn tagged(tags: Option<Value>, name: &str) -> (ObjectId, Document) {
        let mut pairs = vec![("name", Value::String(name.to_string()))];
        if let Some(tags) = tags {
            pairs.push(("tags", tags));
        }
        (ObjectId::new(), Document::from_pairs(pairs))
    }

    fn ints(items: &[i64]) -> Value {
        Value::Array(
            items
                .iter()
                .map(|n| Value::Int(*n))
                .collect()
        )
    }

    #[test]
    fn an_array_sorts_by_its_smallest_element_going_up_and_its_largest_going_down() {
        let p = vec![
            tagged(Some(ints(&[5, 1])), "a"),
            tagged(Some(ints(&[3])), "b"),
            tagged(Some(Value::Int(2)), "c"),
            tagged(Some(ints(&[])), "d"),
            tagged(None, "e"),
            tagged(Some(Value::Array(vec![Value::String(String::from("x")), Value::Int(0)])), "f")
        ];
        // keys going up: d nothing, e null, f 0, a 1, c 2, b 3
        let up = run(&p, vec![("tags", Direction::Ascending)], 0, None);
        assert_eq!(up, ["d", "e", "f", "a", "c", "b"]);
        // keys going down: f "x", a 5, b 3, c 2, e null, d nothing
        let down = run(&p, vec![("tags", Direction::Descending)], 0, None);
        assert_eq!(down, ["f", "a", "b", "c", "e", "d"]);
    }

    #[test]
    fn arrays_with_the_same_key_go_by_id_and_a_second_field_breaks_the_tie() {
        let mut p = vec![
            tagged(Some(ints(&[1, 9])), "x"),
            tagged(Some(ints(&[1, 2])), "y"),
            tagged(Some(ints(&[1])), "z")
        ];
        // all three are 1 going up, so ids decide, which is the order they were made in
        p.sort_by_key(|(id, _)| *id);
        let by_id: Vec<String> = p
            .iter()
            .map(|(_, d)| d.text_field("name").unwrap())
            .collect();
        assert_eq!(run(&p, vec![("tags", Direction::Ascending)], 0, None), by_id);
        assert_eq!(run(&p, vec![("tags", Direction::Descending)], 0, None), ["x", "y", "z"]);
    }

    #[test]
    fn a_nested_array_is_one_element() {
        let inner = |n: i64| Value::Array(vec![Value::Int(n)]);
        let p = vec![
            tagged(Some(Value::Array(vec![inner(5), Value::Int(9)])), "a"),
            tagged(Some(Value::Array(vec![Value::Int(7)])), "b")
        ];
        // a's elements are 9 and [5], and a number is before an array, so its smallest is 9
        assert_eq!(run(&p, vec![("tags", Direction::Ascending)], 0, None), ["b", "a"]);
        assert_eq!(run(&p, vec![("tags", Direction::Descending)], 0, None), ["a", "b"]);
    }

    #[test]
    fn sorts_on_a_path_through_an_array_of_documents() {
        let item = |price: i64| {
            Value::Document(Document::from_pairs(vec![("price", Value::Int(price))]))
        };
        let shop = |name: &str, prices: Option<&[i64]>| {
            let mut pairs = vec![("name", Value::String(name.to_string()))];
            if let Some(prices) = prices {
                pairs.push((
                    "items",
                    Value::Array(
                        prices
                            .iter()
                            .map(|p| item(*p))
                            .collect()
                    ),
                ));
            }
            (ObjectId::new(), Document::from_pairs(pairs))
        };
        let p = vec![
            shop("a", Some(&[5, 20])),
            shop("b", Some(&[30, 3])),
            shop("c", Some(&[10])),
            shop("x", None),
            shop("e", Some(&[]))
        ];
        let up = run(&p, vec![("items.price", Direction::Ascending)], 0, None);
        assert_eq!(up[2..], ["b", "a", "c"]);
        assert_eq!(up[..2], ["x", "e"]);
        let down = run(&p, vec![("items.price", Direction::Descending)], 0, None);
        assert_eq!(down[..3], ["b", "a", "c"]);
        let first = run(&p, vec![("items.0.price", Direction::Ascending)], 0, None);
        assert_eq!(first[2..], ["a", "c", "b"]);
    }

    // cargo test --release sort_bench -- --ignored --nocapture
    #[test]
    #[ignore]
    fn sort_bench() {
        let p: Vec<_> = (0..100_000i64)
            .map(|i| doc(Some((i * 7919) % 10_007), &format!("n{}", (i * 31) % 1000)))
            .collect();
        let cases = [
            ("age", vec![("age", Direction::Ascending)], None),
            ("age limit 10", vec![("age", Direction::Ascending)], Some(10)),
            (
                "name, age desc",
                vec![("name", Direction::Ascending), ("age", Direction::Descending)],
                None,
            ),
        ];
        for (label, sort, limit) in cases {
            let options = FindOptions {
                sort: sort
                    .into_iter()
                    .map(|(f, d)| (f.to_string(), d))
                    .collect(),
                skip: 0,
                limit,
            };
            let found: Vec<_> = p
                .iter()
                .map(|(id, doc)| (id, doc))
                .collect();
            let start = std::time::Instant::now();
            let found = arrange(found, &options);
            println!(
                "{:16} {:8.2} ms  {} docs",
                label,
                start.elapsed().as_secs_f64() * 1000.0,
                found.len()
            );
        }
    }
}
