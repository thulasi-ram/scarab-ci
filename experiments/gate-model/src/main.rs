//! Runs every check and prints the tables the README reports.
//! `cargo run --release` (add `-- --traces` for every counterexample).

use gate_model::{check_gates, check_lanes, lanes, model::Flags, scenarios, Outcome};

/// A property's id: the first word of its name.
fn id(property: &str) -> &str {
    property.split(' ').next().unwrap_or(property)
}

fn print_whole_space(out: &Outcome) {
    let reached: Vec<&str> = out.reached.iter().map(|r| id(r)).collect();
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

/// One row for each scenario that finds `bug`.
fn print_seeded(bug: &str, outs: &[Outcome]) {
    for out in outs {
        for f in &out.failures {
            println!(
                "| {} | {} | {} | {} | {:.2?} | {} |",
                bug,
                out.scenario,
                f.property,
                f.states_visited,
                f.elapsed,
                f.trace.len()
            );
        }
    }
    if outs.iter().all(|o| o.failures.is_empty()) {
        println!("| {bug} | (none) | not found | | | |");
    }
}

fn main() {
    let traces = std::env::args().any(|a| a == "--traces");

    println!("## All flags off (whole state space)\n");
    println!("| Scenario | States | Max depth | Time | Result | Reached |");
    println!("|---|---|---|---|---|---|");
    for sc in scenarios() {
        print_whole_space(&check_gates(&sc, Flags::default(), false));
    }
    print_whole_space(&check_lanes(lanes::Flags::default(), false));

    println!("\n## Seeded bugs (stop soon after the first failed property)\n");
    println!("| Bug | Scenario | Found by | States visited | Time | Trace length |");
    println!("|---|---|---|---|---|---|");
    let mut shown: Vec<(&str, Vec<Outcome>)> = Vec::new();
    for (bug, flags) in Flags::all() {
        let outs: Vec<Outcome> =
            scenarios().iter().map(|sc| check_gates(sc, flags, true)).collect();
        print_seeded(bug, &outs);
        shown.push((bug, outs));
    }
    for (bug, flags) in lanes::Flags::all() {
        let outs = vec![check_lanes(flags, true)];
        print_seeded(bug, &outs);
        shown.push((bug, outs));
    }

    if traces {
        println!("\n## Counterexamples\n");
        for (bug, outs) in shown {
            for out in outs {
                for f in out.failures {
                    println!("{bug} / {} / {}:\n  {}\n", out.scenario, f.property, f.trace.join(" -> "));
                }
            }
        }
    }
}
