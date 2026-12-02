//! Runs every check and prints the tables the README reports.
//! `cargo run --release` (add `-- --traces` for every counterexample).

use gate_model::{check, model, model::Flags, scenarios};

fn main() {
    let traces = std::env::args().any(|a| a == "--traces");

    println!("## All flags off (whole state space)\n");
    println!("| Scenario | States | Max depth | Time | Result | Reached |");
    println!("|---|---|---|---|---|---|");
    for sc in scenarios() {
        let out = check(model(&sc, Flags::default()), false);
        let reached: Vec<&str> = out.reached.iter().map(|r| &r[..2]).collect();
        let result = if out.failures.is_empty() {
            "pass".to_string()
        } else {
            out.failures.iter().map(|f| f.property).collect::<Vec<_>>().join("; ")
        };
        println!(
            "| {} | {} | {} | {:.2?} | {} | {} |",
            out.scenario,
            out.states,
            out.max_depth,
            out.elapsed,
            result,
            reached.join(" ")
        );
    }

    println!("\n## Seeded bugs (stop soon after the first failed property)\n");
    println!("| Bug | Scenario | Found by | States visited | Time | Trace length |");
    println!("|---|---|---|---|---|---|");
    let mut shown = Vec::new();
    for (bug, flags) in Flags::all() {
        let mut any = false;
        for sc in scenarios() {
            let out = check(model(&sc, flags), true);
            for f in &out.failures {
                any = true;
                println!(
                    "| {} | {} | {} | {} | {:.2?} | {} |",
                    bug,
                    out.scenario,
                    f.property,
                    f.states_visited,
                    f.elapsed,
                    f.trace.len()
                );
                shown.push((bug, out.scenario, f.property, f.trace.clone()));
            }
        }
        if !any {
            println!("| {bug} | (none) | not found | | | |");
        }
    }

    if traces {
        println!("\n## Counterexamples\n");
        for (bug, sc, prop, trace) in shown {
            println!("{bug} / {sc} / {prop}:\n  {}\n", trace.join(" -> "));
        }
    }
}
