//! **No Step of the whole e2e suite reads a blob its token does not cover.**
//!
//! The Depot checks every blob read of a Step against the inputs its token
//! names. In `enforce` (`workspace.blobAuthz`), the default, it refuses a read
//! outside them and counts it; in `log` it serves and counts it. The count
//! must not move while the suite runs: a refused Cache restore is only a miss,
//! so the suite could pass with it. The gate adds both modes up, so it holds
//! in either.
//!
//! Three tests that are one gate, run by `deploy/kind/e2e.sh` in this order
//! with the suite between them, each by its exact name:
//!
//! 1. [`the_counters_before_the_suite`] writes the starting counters to the
//!    file `SCARAB_E2E_DEPOT_AUTHZ` names;
//! 2. [`no_read_fell_outside_its_token`], before `crash_resume`, so a Depot
//!    that dies there does not take the suite's count with it;
//! 3. [`no_read_fell_outside_its_token_and_a_foreign_one_is_counted`], last:
//!    the same check, then the control. The control leaves the counter at 1.
//!
//! They are `#[ignore]`d, and reaching one without its environment is a
//! failure: a gate that skips is not a gate.

mod support;

use std::path::PathBuf;

use scarab_chaos::env::{kube_client, Api};
use scarab_chaos::probes::depot_authz::{control, pods::Depots, Record};
use scarab_chaos::scenario::workload_image;
use scarab_executor_k8s::workspace_token;
use support::*;

fn var(key: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| panic!("{key} is not set; run `just test e2e`, or `just test e2e depot-authz` for this gate alone"))
}

fn record_file() -> PathBuf {
    PathBuf::from(var("SCARAB_E2E_DEPOT_AUTHZ"))
}

async fn depots() -> Depots {
    Depots::connect(&kubeconfig(), &namespace(), "scarab")
        .await
        .expect("the kind cluster answers")
}

/// Everything since the start: each read outside its token's roots fails
/// with the Run, the Step and the blob, and so does a Depot that restarted
/// and lost its count.
async fn check_since_the_start(depots: &Depots) {
    let file = record_file();
    let mut record = Record::read(&file).unwrap().unwrap_or_else(|| {
        panic!(
            "{} is missing: the counters were not read before the suite, so nothing can be said",
            file.display()
        )
    });
    depots.close(&mut record).await.expect("read the Depot");
    let mut wrong = record.findings();
    wrong.extend(record.unproven(|_, _| false));
    assert!(
        wrong.is_empty(),
        "the Depot's blob authorization (`workspace.blobAuthz`) and this suite disagree:\n  - {}",
        wrong.join("\n  - ")
    );
    println!(
        "depot authz: 0 reads outside their token's roots since the start; the Depot worked out \
         what a token covers {} time(s)",
        record.walks()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a part of the depot-authz gate of `just test e2e`"]
async fn the_counters_before_the_suite() {
    let file = record_file();
    let record = depots().await.start().await.expect("read the Depot");
    record.write(&file).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a part of the depot-authz gate of `just test e2e`"]
async fn no_read_fell_outside_its_token() {
    check_since_the_start(&depots().await).await;
}

/// The control is a Step of a Run of its own. With its token the Depot
/// serves the Step's input and counts nothing; it counts one read of what
/// another Step wrote. The one Depot of this release has the Step's roots
/// from its `/flat`, so the token is minted again with the same claims and an
/// `exp` one second earlier: the Depot has not seen that one, and must work
/// out what it covers.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a part of the depot-authz gate of `just test e2e`"]
async fn no_read_fell_outside_its_token_and_a_foreign_one_is_counted() {
    let depots = depots().await;
    check_since_the_start(&depots).await;

    let secret = var("SCARAB_TEST_WORKSPACE_SECRET");
    let api = Api::new(&base_url()).unwrap();
    let kube = kube_client(&kubeconfig()).await.unwrap();
    let step = control::start(&api, kube, &step_namespace(), &workload_image())
        .await
        .unwrap();
    let checked = async {
        // Its input was fetched: still nothing counted.
        check_since_the_start(&depots).await;
        let now = chrono::Utc::now().timestamp();
        let mut claims = workspace_token::verify(secret.as_bytes(), &step.token, now)
            .map_err(|e| format!("the token of Run {}: {e}", step.run))?;
        claims.exp -= 1;
        let unseen = workspace_token::mint(secret.as_bytes(), &claims);
        let mut said = Vec::new();
        for r in depots.read().await? {
            let counted = step.read_own(&depots, &r.pod, &unseen).await?;
            if counted.walks == 0 {
                return Err(format!(
                    "{} served a blob for a token it had not seen without working out what the \
                     token covers (is `workspace.blobAuthz` off?)",
                    r.pod
                ));
            }
            said.push(step.read_foreign(&depots, &r.pod, &unseen).await?);
        }
        Ok::<_, String>(said)
    }
    .await;
    // Before the verdict: a step Pod left running blocks the next mode switch.
    let stopped = step.stop(&api).await;
    for line in checked.unwrap() {
        println!("depot authz control: {line}");
    }
    stopped.unwrap();
}
