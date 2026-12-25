//! Score manually annotated review artifacts against a fixed benchmark corpus.

use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitCode;

#[derive(Deserialize)]
struct Corpus {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    id: String,
    url: String,
    head: String,
    accepted_findings: Option<BTreeSet<String>>,
}

#[derive(Deserialize)]
struct Run {
    version: String,
    cases: BTreeMap<String, Review>,
}

#[derive(Deserialize)]
struct Review {
    artifact: String,
    findings: Option<Vec<Annotation>>,
}

#[derive(Deserialize)]
struct Annotation {
    extra: bool,
    #[serde(default)]
    accepted_reference: BTreeSet<String>,
}

pub(crate) fn run(args: &[std::ffi::OsString]) -> ExitCode {
    let [corpus, run] = args else {
        eprintln!("Usage: pr_agent evaluate-review CORPUS.json RUN.json");
        return ExitCode::from(2);
    };
    match score(Path::new(corpus), Path::new(run)) {
        Ok(report) => {
            println!("{report:#}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("Could not score the review run: {error}");
            ExitCode::FAILURE
        }
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("{}: {error}", path.display()))
}

fn score(corpus_path: &Path, run_path: &Path) -> Result<Value, String> {
    let corpus: Corpus = read_json(corpus_path)?;
    let run: Run = read_json(run_path)?;
    let directory = run_path.parent().unwrap_or_else(|| Path::new("."));
    let mut ids = BTreeSet::new();
    let mut accepted = 0;
    let mut matched = 0;
    let mut extra = 0;
    let mut annotated = 0;
    let mut unscored = Vec::new();
    let mut failed = Vec::new();
    let mut elapsed_ms = 0;
    let mut total_tokens = 0;
    let mut cost = None;
    let mut missing_cost = 0;
    for case in &corpus.cases {
        if !ids.insert(case.id.as_str()) {
            return Err(format!("Duplicate corpus case {}", case.id));
        }
        let Some(review) = run.cases.get(&case.id) else {
            unscored.push(&case.id);
            continue;
        };
        let artifact: Value = read_json(&directory.join(&review.artifact))?;
        if artifact["head_sha"].as_str() != Some(&case.head)
            || artifact["pr_url"].as_str() != Some(&case.url)
        {
            return Err(format!(
                "Artifact does not match the URL and head of case {}",
                case.id
            ));
        }
        elapsed_ms += artifact["usage"]["elapsed_ms"].as_u64().unwrap_or_default();
        total_tokens += artifact["usage"]["total_tokens"]
            .as_u64()
            .unwrap_or_default();
        if let Some(value) = artifact["usage"]["cost"].as_f64() {
            cost = Some(cost.unwrap_or(0.0) + value);
        } else {
            missing_cost += 1;
        }
        if matches!(
            artifact["coverage"]["status"].as_str(),
            Some("failed" | "timeout")
        ) {
            failed.push(&case.id);
            if let Some(truth) = &case.accepted_findings {
                accepted += truth.len();
            } else {
                unscored.push(&case.id);
            }
            continue;
        }
        let (Some(truth), Some(labels)) = (&case.accepted_findings, &review.findings) else {
            unscored.push(&case.id);
            continue;
        };
        let count = artifact["review"]["key_issues_to_review"]
            .as_array()
            .ok_or_else(|| format!("Artifact has no findings list for {}", case.id))?
            .len();
        if labels.len() != count {
            return Err(format!("Expected {count} annotations for {}", case.id));
        }
        let mut found = BTreeSet::new();
        for annotation in labels {
            if !annotation.accepted_reference.is_subset(truth)
                || (annotation.extra && !annotation.accepted_reference.is_empty())
            {
                return Err(format!("Inconsistent finding annotation for {}", case.id));
            }
            found.extend(annotation.accepted_reference.iter());
        }
        annotated += 1;
        accepted += truth.len();
        matched += found.len();
        extra += labels.iter().filter(|label| label.extra).count();
    }
    if let Some(unknown) = run.cases.keys().find(|id| !ids.contains(id.as_str())) {
        return Err(format!("Unknown corpus case {unknown}"));
    }
    Ok(json!({
        "version": run.version,
        "corpus_cases": corpus.cases.len(),
        "annotated_reviews": annotated,
        "accepted_reference_findings": accepted,
        "matched_reference_findings": matched,
        "accepted_reference_recall": (accepted > 0).then(|| matched as f64 / accepted as f64),
        "extra_findings": (annotated > 0).then_some(extra),
        "unscored_cases": unscored,
        "failed_cases": failed,
        "elapsed_ms": elapsed_ms,
        "total_tokens": total_tokens,
        "reported_cost": cost,
        "artifacts_missing_cost": missing_cost,
    }))
}
