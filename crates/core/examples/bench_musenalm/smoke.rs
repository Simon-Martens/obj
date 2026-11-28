use std::{
    collections::{BTreeMap, HashSet},
    error::Error,
    fs::File,
    io::{self, Write},
    path::Path,
    process::{ChildStdin, Command, Stdio},
};

use obj_core::Collection;
use serde_json::{Value, json};
use unicode_casefold::{Locale, UnicodeCaseFold, Variant};

use crate::{
    check,
    fixture::{Fixture, Input},
    report,
    workload::Case,
};

const PROGRAM: &str = include_str!("smoke.jq");

pub(crate) fn run(
    root: &Path,
    fixture: &Fixture,
    indexed: &[Collection<'_, serde_json::Value>],
    cases: &[Case],
) -> Result<(), Box<dyn Error>> {
    assert_eq!(fixture.collections.len(), indexed.len());
    let folds = case_folds();
    let mut checked = HashSet::new();
    let mut collection_queries = 0;
    for (input, collection) in fixture.collections.iter().zip(indexed) {
        let selected: Vec<_> = cases
            .iter()
            .filter(|case| case.includes(input.name))
            .collect();
        let mut expected = jq(root, input, &selected, &folds)?;
        if expected.len() != selected.len() {
            return Err(
                io::Error::other(format!("jq case count differs for {}", input.name)).into(),
            );
        }
        for (case, result) in selected.into_iter().zip(&mut expected) {
            compare(input, collection, case, result)?;
            checked.insert(case.name);
            collection_queries += 1;
        }
    }
    if checked.len() != cases.len() {
        return Err(io::Error::other("some quick cases have no jq comparison").into());
    }
    let rows: usize = fixture
        .collections
        .iter()
        .map(|input| input.stems.len())
        .sum();
    println!(
        "jq matched {} cases ({collection_queries} collection queries) over {rows} records",
        checked.len()
    );
    Ok(())
}

fn jq(
    root: &Path,
    input: &Input,
    cases: &[&Case],
    folds: &BTreeMap<String, String>,
) -> Result<Vec<Value>, Box<dyn Error>> {
    let mut child = Command::new("jq")
        .args(["--compact-output", PROGRAM])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| io::Error::other(format!("could not start jq ({error})")))?;
    let stdin = child.stdin.take().expect("requested a jq input pipe");
    let write_result = write_input(stdin, root, input, cases, folds);
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!("jq failed for {} ({message})", input.name)).into());
    }
    write_result?;
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn write_input(
    mut stdin: ChildStdin,
    root: &Path,
    input: &Input,
    cases: &[&Case],
    folds: &BTreeMap<String, String>,
) -> Result<(), Box<dyn Error>> {
    let requests: Vec<_> = cases
        .iter()
        .map(|case| {
            json!({
                "case": case.name, "request": report::request(&case.query)
            })
        })
        .collect();
    stdin.write_all(b"{\"case_folds\":")?;
    serde_json::to_writer(&mut stdin, folds)?;
    stdin.write_all(b",\"cases\":")?;
    serde_json::to_writer(&mut stdin, &requests)?;
    stdin.write_all(b",\"records\":[")?;

    // Let jq decode the original files in the same filename order as the benchmark.
    // The single JSON input keeps jq's output pending until this pipe has been written.
    let directory = root.join(input.name);
    for (index, stem) in input.stems.iter().enumerate() {
        if index > 0 {
            stdin.write_all(b",")?;
        }
        let path = directory.join(format!("{stem}.json"));
        let mut file = File::open(&path)?;
        io::copy(&mut file, &mut stdin)?;
    }
    stdin.write_all(b"]}\n")?;
    Ok(())
}

fn compare(
    input: &Input,
    indexed: &Collection<'_, serde_json::Value>,
    case: &Case,
    expected: &mut Value,
) -> Result<(), Box<dyn Error>> {
    if expected["case"].as_str() != Some(case.name) {
        return Err(io::Error::other(format!("unexpected jq case for {}", input.name)).into());
    }
    let mut all = case.query.clone();
    all.offset = 0;
    all.limit = None;
    let (_, actual_order) = check::collect(indexed, &all)?;
    let expected_order: Vec<u64> = serde_json::from_value(expected["ordered"].take())?;
    check::equal_ordinals(input, case, "jq full order", &expected_order, &actual_order)?;

    let (summary, actual_page) = check::collect(indexed, &case.query)?;
    if expected["total"].as_u64() != Some(summary.total)
        || expected["emitted"].as_u64() != Some(summary.emitted)
    {
        return Err(io::Error::other(format!(
            "{} / {} has jq counts {}/{} and obj-core counts {}/{}",
            input.name,
            case.name,
            expected["total"],
            expected["emitted"],
            summary.total,
            summary.emitted,
        ))
        .into());
    }
    let expected_page: Vec<u64> = serde_json::from_value(expected["page"].take())?;
    check::equal_ordinals(input, case, "jq page", &expected_page, &actual_page)?;
    Ok(())
}

fn case_folds() -> BTreeMap<String, String> {
    (128..=u32::from(char::MAX))
        .filter_map(char::from_u32)
        .filter_map(|scalar| {
            let folded = scalar.case_fold_with(Variant::Full, Locale::NonTurkic);
            if folded.clone().eq([scalar]) {
                return None;
            }
            Some((scalar.to_string(), folded.collect::<String>()))
        })
        .collect()
}
