//! Release benchmark over the checked-in Musenalm JSON records.

mod check;
mod fixture;
mod measure;
mod report;
mod smoke;
mod workload;

use std::{env, error::Error, io, path::Path, time::Instant};

use obj_core::{BuildOptions, Collection, Settings};
use serde_json::{Value, json};

use fixture::Fixture;

const BUILD_REPETITIONS: usize = 3;

fn main() -> Result<(), Box<dyn Error>> {
    let profile = Profile::parse()?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/musenalm/data");
    let started = Instant::now();
    let fixture = Fixture::load(&root, profile.records_max())?;
    let load_ns = started.elapsed().as_nanos();
    profile.check_corpus(&fixture)?;

    let settings: Vec<_> = fixture
        .collections
        .iter()
        .map(|input| Settings {
            auto_fts: true,
            fields: workload::fields(input.name),
        })
        .collect();
    let cases = match profile {
        Profile::Quick => workload::quick_cases(),
        Profile::JqSmoke => workload::smoke_cases(),
        Profile::Full => workload::cases(),
    };
    if profile == Profile::JqSmoke {
        let indexed = fixture.build(settings, BuildOptions::default())?;
        return smoke::run(&root, &fixture, &indexed, &cases);
    }
    benchmark(&fixture, &settings, &cases, profile, load_ns)
}

fn benchmark(
    fixture: &Fixture,
    settings: &[Settings],
    cases: &[workload::Case],
    profile: Profile,
    load_ns: u128,
) -> Result<(), Box<dyn Error>> {
    let scans = fixture.build(
        vec![
            Settings {
                auto_fts: false,
                fields: vec![]
            };
            settings.len()
        ],
        BuildOptions::default(),
    )?;
    let (checked, build_diagnostics) = validate(fixture, settings, &scans, cases, profile)?;
    let one_worker = BuildOptions {
        max_workers: Some(std::num::NonZeroUsize::MIN),
    };
    let (_, serial_samples_ns) = measure_builds(fixture, settings, one_worker)?;
    let (indexed, build_samples_ns) = measure_builds(fixture, settings, BuildOptions::default())?;
    let queries = measure::queries(fixture, &indexed, &scans, cases, &checked)?;

    let report = json!({
        "profile": profile.name(),
        "environment": report::environment(),
        "corpus": fixture.identity(),
        "load_ms": report::milliseconds(load_ns),
        "settings": report::settings(fixture, settings),
        "validation": {
            "ordered_identity_parity": true,
            "page_parity": true,
            "workload_cases": cases.len(),
            "full_count_anchors_checked": if profile == Profile::Full { 7 } else { 0 },
        },
        "one_worker_build_samples_ms": serial_samples_ns.map(report::milliseconds),
        "one_worker_build_median_ms": report::milliseconds(measure::median(serial_samples_ns)),
        "build_samples_ms": build_samples_ns.map(report::milliseconds),
        "build_median_ms": report::milliseconds(measure::median(build_samples_ns)),
        "build_diagnostics": build_diagnostics,
        "queries": queries,
    });
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, &report)?;
    use io::Write;
    writeln!(stdout)?;
    Ok(())
}

fn validate(
    fixture: &Fixture,
    settings: &[Settings],
    scans: &[Collection<'_, serde_json::Value>],
    cases: &[workload::Case],
    profile: Profile,
) -> Result<(Vec<check::Verified>, Vec<Value>), Box<dyn Error>> {
    let mut indexes = Vec::with_capacity(settings.len());
    let mut diagnostics = Vec::with_capacity(settings.len());
    for (input, settings) in fixture.collections.iter().zip(settings) {
        let (collection, measured) =
            Collection::build_with_diagnostics(&input.records, settings.clone())?;
        indexes.push(collection);
        diagnostics.push(report::build(input.name, measured));
    }
    let checks = cases
        .iter()
        .map(|case| check::query(fixture, &indexes, scans, case, profile == Profile::Full))
        .collect::<Result<Vec<_>, _>>()?;
    // The verification indexes are dropped before any measured build or query.
    Ok((checks, diagnostics))
}

fn measure_builds<'fixture>(
    fixture: &'fixture Fixture,
    settings: &[Settings],
    options: BuildOptions,
) -> Result<
    (
        Vec<Collection<'fixture, serde_json::Value>>,
        [u128; BUILD_REPETITIONS],
    ),
    obj_core::Error,
> {
    let mut samples = [0; BUILD_REPETITIONS];
    let mut built = Vec::new();
    for elapsed_ns in &mut samples {
        drop(built);
        let settings = settings.to_vec();
        let started = Instant::now();
        built = fixture.build(settings, options)?;
        *elapsed_ns = started.elapsed().as_nanos();
    }
    Ok((built, samples))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Profile {
    Quick,
    Full,
    JqSmoke,
}

impl Profile {
    fn parse() -> io::Result<Self> {
        let arguments: Vec<_> = env::args().skip(1).collect();
        match arguments.as_slice() {
            [profile] if profile == "quick" => Ok(Self::Quick),
            [profile] if profile == "full" => Ok(Self::Full),
            [profile] if profile == "jq-smoke" => Ok(Self::JqSmoke),
            _ => Err(io::Error::other(
                "usage: bench_musenalm <quick|full|jq-smoke>",
            )),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::Full => "full",
            Self::JqSmoke => "jq-smoke",
        }
    }

    fn records_max(self) -> usize {
        match self {
            Self::Quick | Self::JqSmoke => 512,
            Self::Full => usize::MAX,
        }
    }

    fn check_corpus(self, fixture: &Fixture) -> io::Result<()> {
        const COUNTS: [usize; 7] = [4010, 133948, 4928, 4180, 8, 210, 1202];
        for (collection, full_count) in fixture.collections.iter().zip(COUNTS) {
            let expected = full_count.min(self.records_max());
            let actual = collection.stems.len();
            if actual != expected {
                return Err(io::Error::other(format!(
                    "{} contains {actual} records, expected {expected}",
                    collection.name
                )));
            }
        }
        Ok(())
    }
}
