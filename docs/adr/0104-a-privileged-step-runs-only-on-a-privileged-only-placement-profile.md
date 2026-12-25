# 0104. A privileged Step runs only on a privileged-only placement profile

- **Status:** Accepted
- **Date:** 2026-12-25
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0039](0039-privileged-images.md) (governed grants),
  [0055](0055-placement-profiles.md) (placement profiles),
  [0090](0090-cloud-identities.md) (a Step with a cloud identity gets no shared
  ServiceAccount)
- **Changes in 0039:** §4 to §6: an admitted `privileged`, or a capability beyond Docker's default set, needs a
  privileged-only profile too
- **Changes in 0055:** §B, a second mark on a profile and who may name it; §C and the merge order, a marked profile
  is merged last and can take the place of the default one
- **Ticket:** git-bug 625c337

## Context

An Environment's privilege grant approves an image digest. It does not approve what the Step runs in that image,
which is the author's `command`. A container with `privileged` can read every Secret used on its node, and some
capabilities beyond Docker's default set lead there too. Until now such a Step could be scheduled beside any other
Step's Pod, or beside the server's.

### Example

1. An org admin of `acme` grants `privileged` to the image `flasher@sha256:…` for the Project `web` in `prod`.
2. Somebody with Write on `web` changes that Step's `command`. The digest is the same, so the grant still holds.
3. The Step lands on a node where a deploy Step of another Project runs, and reads its Secrets.

## Decision

### 1. The mark

An operator marks a PlacementProfile `privileged_only: true`. It is the operator's word that the nodes the profile
chooses run only Steps with a privileged grant, or that its `runtimeClassName` gives each Pod its own VM. Scarab does
not look at the nodes.

A **privileged grant** is `privileged`, or a capability that is not in Docker's default set of 14. The list names what
is safe, so a spelling it does not know counts as a privileged grant. `run_as_root` alone is none.

The mark is not called "isolated": two privileged Steps on one node are not kept apart from each other.

### 2. The rule

A Step with a privileged grant runs on no other kind of profile, and no other Step may name a privileged-only one. It
holds for every compiled Step: those of the Pipeline file, a Library, an invoked Pipeline and a matrix. It reads the
grants that were admitted.

| The Step has a privileged grant and | What happens |
|---|---|
| names a privileged-only profile | it runs there |
| names none, and the install has one | Scarab adds it |
| names none, and the install has several | refused: name one |
| the install has none | refused |

Run creation refuses, and so do the policy test and `validate --server`, with one text that lists no profile the
author did not write. The launch asks again from the stored Step, so a Run from before the upgrade, a Rerun and a
Retry are checked too. A refusal there is a `Config` failure: the Step fails once and is not retried.

### 3. How the profile is applied

- It is merged last, whatever order the author wrote. `[shed, big]` with `pool` set in both gives the Pod `shed`'s.
- When Scarab adds it, the Step does not get the `default: true` profile. The two could choose nodes that no node is
  both of.
- A profile Scarab added is a layer the Step did not name. Beside `identities:` it applies without its
  ServiceAccount, and the Run page says so. One the Step named is refused, as before.

### 4. What is refused at start

By the server and by the chart, whose default strategy stops the old server first: a privileged-only profile that does
not say where its Pods run (a `nodeSelector`, a required node affinity or a `runtimeClassName`), that is also `default`
or `registry_auth_only`, or whose name another entry has. The chart also refuses a profile key the server does not
know and a mark that is neither `true` nor `false`, which the server cannot load.

### 5. What is warned about at start

- The profile's tolerations name no taint, or the baseline, another profile or `author_overlay.toleration_keys`
  tolerates one of its taints. Neither is said of a profile with a `runtimeClassName`.
- The baseline or a profile that is not privileged-only opens a way to other Pods' Secrets by itself: a container with
  a privileged grant, `hostPID`, or a `hostPath` volume that contains or lies in `/var/lib/kubelet`. It is not a full
  list: `hostNetwork`, `hostIPC` and other `hostPath` volumes are left out, because caches use them and a warning that
  is always there is not read.
- `allow_privileged_on_shared_nodes` is set.

### 6. The way out

`scarab.placement.allow_privileged_on_shared_nodes: true` lets these Steps run beside other Pods while no profile is
privileged-only, as they did before. It is off by default. With a privileged-only profile it changes nothing.

### 7. What the Run page shows

The profile's name, whether Scarab added it, and the grants that need it, worked out from the placement config when
the page is read. The server's log line at each Attempt is the record of where the Step went.

## Consequences

- An install that uses privileged grants and has no such profile refuses those Steps after the upgrade.
- A Step that Scarab places no longer gets the default profile's pull secrets or mounts. Those go in the baseline.
- An operator who marks a profile that is already in use fails the stored Runs that name it. They add a new one.
- The Run page of an old Run can name a profile it never ran on, after a rename.
- Privileged-only profiles belong to the install. Orgs share their nodes, and one Org's privileged Step may read the
  Secrets of another's: beside it, or after it if the first left a process on the node.
- An ordinary Pod can still land on these nodes in five ways:
  1. the baseline tolerates the taint;
  2. the default profile, or another one that is not privileged-only, tolerates it;
  3. `author_overlay.toleration_keys` lists its key, in an Environment that permits `k8s_overlay`;
  4. the chart's own `tolerations`, `workspace.tolerations` or `plugins.tolerations` cover it, which the placement
     config does not show;
  5. the nodes have no taint. A debug Pod, which gets no placement layer, can then land there too.
- Any `runtimeClassName` passes the check in §4. Kubernetes does not say which class uses a VM.
- With several privileged-only profiles, an invoke's profiles do not reach a Library Step that has `forge_token` or
  names its own. The Library has to name the privileged-only one.
- An older server refuses a placement file with `privileged_only`, so the mark and the new image go in one upgrade.
- A privileged Step that is running when the server is replaced keeps its Pod where it is.
- No migration.

## Alternatives considered

- **Write it down and check nothing.** The operator who does not read it has the example above.
- **Remove `privileged`.** Some Steps need it, and they would move to a runner outside Scarab.
- **Read the nodes and their taints.** The server would need rights on Nodes, and a node can change after the check.
- **One privileged Step on a node at a time, always.** It costs a node for each, and does not help when the first leaves
  a process behind. The docs show the anti-affinity for those who want it.
- **Warn for one release, then refuse.** The Secrets stay readable for that release.
- **Store the name of the profile Scarab adds.** A Rerun after a rename would name a profile that is gone.
- **Record the profile on the Run's event log at launch.** It would make the Run page a record. It needs no migration
  and can be added later.
- **Refuse a config in which another layer tolerates the taint.** The config cannot tell a mistake from a taint that
  is meant to be shared, and a server that starts today would stop.
- **Refuse a profile that makes a container privileged by itself.** The same reason, and marking it privileged-only
  would shut out its users, who hold no grant.
