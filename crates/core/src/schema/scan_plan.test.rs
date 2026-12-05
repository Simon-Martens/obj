use super::*;
#[path = "scan_reference.test.rs"]
mod reference;
use serde_json::json;
use std::cell::Cell;

/// Supplies fields in either order and counts shallow reads independently of the schema.
struct Counted<'a> {
    fields: &'a [(String, serde_json::Value)],
    reverse: bool,
    reads: Cell<usize>,
}
impl Record for Counted<'_> {
    fn read(&self, emit: &mut crate::model::Visitor<'_>) -> Result<(), Error> {
        self.reads.set(self.reads.get() + 1);
        if emit(Event::Object)?.is_break() {
            return Ok(());
        }
        for index in 0..self.fields.len() {
            let i = if self.reverse {
                self.fields.len() - 1 - index
            } else {
                index
            };
            let (k, v) = &self.fields[i];
            if emit(Event::Field(k, v))?.is_break() {
                break;
            }
        }
        Ok(())
    }
}

#[test]
fn wide_scan_reads_root_once_and_preserves_base_rule_order() {
    let mut fields = serde_json::Map::new();
    let mut data = Vec::new();
    for i in 0..15 {
        let name = format!("k{i:02}");
        fields.insert(
            name.clone(),
            json!({"type":"string","required":true,"string":{"min_chars":4}}),
        );
        if i % 3 != 0 {
            data.push((name, json!(if i % 3 == 1 { "x" } else { "pass" })));
        }
    }
    for (name, rule, value) in [
        (
            "day",
            json!({"type":"date","temporal":{"min":"2000-01-01"}}),
            json!("1999-12-31"),
        ),
        (
            "num",
            json!({"type":"number","number":{"multiple_of":"2"}}),
            json!(3),
        ),
        (
            "tags",
            json!({"type":"array","array":{"max_items":1},"items":{"type":"email","unique":true},
            "contains":{"type":"integer"}}),
            json!(["bad", "bad"]),
        ),
        (
            "embedded",
            json!({"type":"string","content":{"media_type":"application/json","schema":{
            "type":"object","fields":{"name":{"type":"email","unique":true}}}}}),
            json!("{\"name\":\"bad\"}"),
        ),
    ] {
        fields.insert(name.into(), rule);
        data.push((name.into(), value));
    }
    data.push(("extra".into(), json!(1)));
    let schema =
        serde_json::from_value::<Schema>(json!({"type":"object","additional_fields":false,
        "fields":fields}))
        .unwrap()
        .compile()
        .unwrap();
    let options = SchemaOptions {
        max_violations_per_record: 2,
        ..Default::default()
    };
    let rules = Coverage {
        indexes: &[],
        segments: 1,
        complete_paths: None,
        relations: false,
    }
    .plan(&schema, &options)
    .unwrap();
    let plan = ScanPlan::build(&schema, &rules);
    let mut fs = syntax::FsStatCache::default();
    let mut v = Validator {
        schema: &schema,
        options: &options,
        fs: &mut fs,
        relations: None,
    };
    for reverse in [false, true] {
        let row = Counted {
            fields: &data,
            reverse,
            reads: Cell::new(0),
        };
        let detailed = eval_detailed(&mut v, &plan, &row).unwrap();
        assert_eq!(row.reads.get(), 1);
        let mut flags = vec![false; rules.len()];
        let mut keys = Vec::new();
        assert!(
            eval_bulk(
                &mut v,
                &plan,
                &row,
                Some(&mut flags),
                Some(&mut |i, k| keys.push((i, k)))
            )
            .unwrap()
        );
        assert_eq!(row.reads.get(), 2);
        assert_eq!(keys.len(), 3);
        // Compare each report with the former path-at-a-time evaluator, including truncation.
        for (i, r) in rules.iter().enumerate() {
            if r.check == Check::Unique {
                continue;
            }
            let mut reference = Collector::new(&options, false).unwrap();
            reference::scan(&mut v, r, &row, &mut reference).unwrap();
            assert_eq!(flags[i], !reference.result.valid);
            assert_eq!(
                detailed.get(&i).map(|d| &d.result),
                (!reference.result.valid).then_some(&reference.result)
            );
        }
    }
}
