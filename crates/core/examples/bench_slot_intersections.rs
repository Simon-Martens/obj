//! Compare sparse, dense and mixed queries on eight full segments. Run in release mode.
use obj_core::{CaseSensitivity, Collection, Query, Settings, Term};
use serde_json::json;
use std::{error::Error, hint::black_box, time::Instant};

/// An indexed field expression and an optional full-text term in caller order.
struct Case {
    name: &'static str,
    filter: &'static str,
    text: Option<&'static str>,
    text_first: bool,
    expected: u64,
    repeats: u32,
}

impl Case {
    fn query(&self) -> Result<Query<'static>, obj_core::Error> {
        let mut query = Query::parse(self.filter)?;
        if let Some(needle) = self.text {
            let term = Term::Fts {
                index: None,
                needle: needle.into(),
                case: CaseSensitivity::Sensitive,
            };
            if self.text_first {
                query.terms.insert(0, term);
            } else {
                query.terms.push(term);
            }
        }
        // Count and verify every match while excluding page delivery from the timings.
        query.limit = Some(0);
        Ok(query)
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let records: Vec<_> = (0..32768)
        .map(|i| {
            json!({
                "a": i % 2048,
                "b": i % 1024,
                "x": i % 2,
                "y": i % 3,
                "text": if i % 13 == 0 { "shared rare token" } else { "shared common text" },
            })
        })
        .collect();
    let settings = Settings {
        fields: ["a", "b", "x", "y"]
            .into_iter()
            .map(str::parse)
            .collect::<Result<_, _>>()?,
        auto_fts: true,
        ..Default::default()
    };
    let started = Instant::now();
    let collection = Collection::build(&records, settings)?;
    let build_seconds = started.elapsed().as_secs_f64();
    let cases = [
        ("sparse/sparse", "a = 7 && b = 7", None, false, 16, 500),
        ("sparse/dense", "a = 7 && x = 1", None, false, 16, 500),
        ("dense/sparse", "x = 1 && a = 7", None, false, 16, 500),
        ("dense/dense", "x = 1 && y = 1", None, false, 5462, 500),
        (
            "sparse then dense text",
            "a = 7",
            Some("shared"),
            false,
            16,
            500,
        ),
        (
            "sparse then selective text",
            "a = 7",
            Some("rare"),
            false,
            1,
            500,
        ),
        (
            "dense text then sparse",
            "a = 7",
            Some("shared"),
            true,
            16,
            20,
        ),
        (
            "dense then selective text",
            "x = 1",
            Some("rare"),
            false,
            1260,
            20,
        ),
        (
            "field OR and subtraction",
            "x = 1 || !(a = 7)",
            None,
            false,
            32768,
            500,
        ),
    ];
    let mut queries = Vec::new();
    for (name, filter, text, text_first, expected, repeats) in cases {
        let case = Case {
            name,
            filter,
            text,
            text_first,
            expected,
            repeats,
        };
        let query = case.query()?;
        let run = || {
            collection
                .query(black_box(&query))
                .for_each(|_| {})
                .unwrap()
                .total
        };
        assert_eq!(run(), case.expected, "{}", case.name);
        let start = Instant::now();
        for _ in 0..case.repeats {
            assert_eq!(black_box(run()), case.expected);
        }
        let micros = start.elapsed().as_secs_f64() * 1e6 / f64::from(case.repeats);
        queries.push(json!({"case":case.name,"hits":case.expected,"us_per_query":micros}));
    }
    println!(
        "{}",
        json!({"build_seconds":build_seconds,"queries":queries})
    );
    Ok(())
}
