# Admission denial fixtures

Recorded from clusters, never written by hand. `recorded_from.json` and
`recorded_from_webhooks.json` name the versions, the script and the date.

Each case is the `Status` body the API server answers a Pod create with
(`<case>.json`) and a dry-run create of the same Pod (`<case>.dry_run.json`).
The executor's `k8s_overlay` classifier tests in `src/admission.rs` read them:
`recorded_builtin_denials_are_classified` and
`recorded_webhook_and_scoped_quota_denials_are_classified`.

| Case | Denied by | The classifier |
|---|---|---|
| `vap_forbidden` | a ValidatingAdmissionPolicy with `reason: Forbidden` (403) | may be the overlay's |
| `vap_invalid` | the same policy with no reason (422) | may be the overlay's |
| `resource_quota` | a ResourceQuota (`exceeded quota: `) | a launch error, retried |
| `limit_range` | a LimitRange's max per Container | may be the overlay's |
| `pod_security` | Pod Security `restricted` | may be the overlay's |
| `kyverno` | a Kyverno ValidatingPolicy | may be the overlay's |
| `gatekeeper` | a Gatekeeper constraint | may be the overlay's |
| `quota_scoped` | a ResourceQuota with the scope `NotTerminating` | a launch error, retried |
| `quota_scoped_unset` | the same quota, for a Pod with no memory limit | may be the overlay's |

"May be the overlay's" means the step fails with the API server's reason when
the Pod without its `k8s_overlay` passes a dry run; the test asks the classifier
with that answer. The first five are recorded on the kind stack, the last four
in a kind cluster of their own, `scarab-denials`:

```sh
just stack up                      # if the stack is not running
just test record-denials           # deploy/kind/record-denials.sh
just test record-webhook-denials   # deploy/kind/record-webhook-denials.sh
```

`record-denials` deletes its namespace and policy at the end.
`record-webhook-denials` deletes nothing and prints the command that deletes its
cluster. If a test fails after a recording, the recording shows how the cluster
answers; fix the classifier, not the fixture.
