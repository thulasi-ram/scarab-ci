//! The docs page with every metric, the alerts of the chart, and the code are
//! one list. A scan of the source, because some series show only in some
//! states: the event relay's without a webhook, an expiry's before its first
//! report.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// A metric: whose it is, its name, its type and its labels.
type Metrics = BTreeMap<(&'static str, String), (String, BTreeSet<String>)>;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The name that starts at `text`.
fn name(text: &str) -> &str {
    let end = text.find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'));
    &text[..end.unwrap_or(text.len())]
}

/// Every `# TYPE` line of the crates that answer `/metrics`, with the labels
/// their series are written with.
fn in_the_code() -> Metrics {
    let mut files = Vec::new();
    for krate in std::fs::read_dir(repo().join("crates")).unwrap() {
        let src = krate.unwrap().path().join("src");
        // The fault tests read the Depot's metrics and hold a sample of them.
        if src.is_dir() && !src.to_string_lossy().contains("scarab-chaos") {
            sources(&src, &mut files);
        }
    }
    let mut found = Metrics::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let whose = match file.to_string_lossy().contains("depot/workspaced/") {
            true => "depot",
            false => "server",
        };
        for line in text.split("# TYPE ").skip(1) {
            let metric = name(line);
            let kind = name(line[metric.len()..].trim_start());
            let mut labels = BTreeSet::new();
            for series in text.split(metric).skip(1) {
                let label = name(series.trim_start_matches('{'));
                if series.starts_with('{') && series.contains(&format!("{label}=")) {
                    labels.insert(label.to_string());
                }
            }
            labels.remove("");
            let known = found.insert((whose, metric.to_string()), (kind.to_string(), labels));
            assert!(known.is_none(), "{metric} is declared twice");
        }
    }
    found
}

/// The rows of the two tables of `usage/metrics.mdx`.
fn in_the_docs() -> Metrics {
    let page = repo().join("ui/scarab-docs-ui/src/content/docs/usage/metrics.mdx");
    let text = std::fs::read_to_string(page).unwrap();
    let mut whose = "";
    let mut found = Metrics::new();
    for line in text.lines() {
        whose = match line {
            "## The server" => "server",
            "## The Data Depot" => "depot",
            _ => whose,
        };
        let Some(row) = line.strip_prefix("| `scarab_") else {
            continue;
        };
        let cells: Vec<&str> = row.split('|').map(str::trim).collect();
        let metric = format!("scarab_{}", cells[0].trim_end_matches('`'));
        let labels = cells[2]
            .split(',')
            .map(|label| label.trim().trim_matches('`').to_string())
            .filter(|label| !label.is_empty())
            .collect();
        let known = found.insert((whose, metric.clone()), (cells[1].to_string(), labels));
        assert!(known.is_none(), "{metric} has two rows");
    }
    found
}

/// Kills: a metric added without a word about it; one renamed, given another
/// type or another label, or moved, with the docs left as they were.
#[test]
fn every_metric_is_in_the_reference_and_back() {
    let (code, docs) = (in_the_code(), in_the_docs());
    assert!(code.len() > 50, "the scan found {}", code.len());
    let differ: Vec<_> = code
        .iter()
        .filter(|(metric, what)| docs.get(*metric) != Some(what))
        .map(|(metric, what)| format!("{metric:?} is {what:?}, docs {:?}", docs.get(metric)))
        .chain(
            docs.keys()
                .filter(|metric| !code.contains_key(*metric))
                .map(|metric| format!("{metric:?} is only in the docs")),
        )
        .collect();
    assert!(
        differ.is_empty(),
        "usage/metrics.mdx and the code differ:\n{}",
        differ.join("\n")
    );
}

/// Kills: an alert about a metric that was renamed, which never fires and
/// looks as if all were well.
#[test]
fn every_alert_names_a_metric_that_exists() {
    let rule = repo().join("deploy/helm/scarab/templates/prometheusrule.yaml");
    let text = std::fs::read_to_string(rule).unwrap();
    let code = in_the_code();
    let mut alerts = 0;
    for expr in text.split("- alert: ").skip(1) {
        alerts += 1;
        let (alert, rest) = expr.split_once('\n').unwrap();
        // Up to the labels: the words for a person are not PromQL.
        let promql = rest.split("labels:").next().unwrap();
        let named: Vec<&str> = promql
            .match_indices("scarab_")
            .map(|(at, _)| name(&promql[at..]))
            .collect();
        assert!(
            !named.is_empty() || promql.contains("up{"),
            "{alert} names no metric"
        );
        for metric in named {
            assert!(
                code.contains_key(&("server", metric.to_string())),
                "{alert} is about {metric}, which no server has"
            );
        }
    }
    assert!(alerts >= 8, "{alerts} alerts");
}
