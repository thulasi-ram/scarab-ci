//! The isolation probe's check protocol (ADR-0072 §9): the addresses the
//! probe and the self-check dial, their shell scripts, the deadlines, and
//! how a probe's log lines are read into a verdict. Pure: no Pods, no
//! client. The probe's Pods ([`crate::probe`]) and the Plugin Pod's
//! self-check ([`crate::objects`]) both run these scripts.

use std::collections::BTreeMap;

/// The port the canary listens on.
pub const PROBE_CANARY_PORT: u16 = 8080;

/// The default probe image (`SCARAB_PLUGIN_PROBE_IMAGE` overrides it): its
/// `httpd`, `nc -z`, `wget`, `nslookup` and `timeout` are all the probe and
/// the self-check use. Pinned by digest — the multi-arch index of
/// `busybox:1.36.1` — because the probe's verdict is only as good as the
/// image printing it: a tag a privileged step on the same node could retag
/// in containerd would let a forged image print "passed", and the
/// self-check runs this image in every Plugin Pod.
pub const DEFAULT_PROBE_IMAGE: &str =
    "busybox:1.36.1@sha256:73aaf090f3d85aa34ee199857f03fa3a95c8ede2ffd4cc2cdb5b94e566b11662";

/// The address the internet check dials.
pub const PROBE_INTERNET_ADDR: (&str, u16) = ("1.1.1.1", 443);

/// The address the IPv6 internet check dials (Cloudflare's resolver, like
/// [`PROBE_INTERNET_ADDR`]). On an IPv4-only cluster it is unreached by
/// construction, which is the answer wanted.
pub const PROBE_INTERNET6_ADDR: (&str, u16) = ("2606:4700:4700::1111", 443);

/// The kubelet's port, dialed on the probe Pod's own node. Advisory only: a
/// CNI may leave traffic to node addresses outside NetworkPolicy, and the
/// kubelet authenticates every call, so a reached kubelet is reported, not
/// a failure (git-bug da0af59).
pub const PROBE_KUBELET_PORT: u16 = 10250;

/// The cloud metadata service (AWS, GCP, Azure, OpenStack all answer here):
/// node credentials, if a Plugin can reach it.
pub const PROBE_METADATA_ADDR: (&str, u16) = ("169.254.169.254", 80);

/// The name the DNS check looks up. External, because the channel to close
/// is recursion out of the cluster; absolute (the trailing dot), so the
/// search domains are not walked. Any DNS answer counts — an address,
/// NXDOMAIN, SERVFAIL — so it detects an open resolver even on a cluster
/// with no internet.
pub const PROBE_DNS_NAME: &str = "example.com.";

/// A probe Pod must be done well within this — it is also the Pod's
/// `activeDeadlineSeconds`, so a probe abandoned by a crashed manager cleans
/// itself up.
pub const PROBE_POD_DEADLINE_SECONDS: i64 = 300;

/// How long a Plugin Pod's self-check keeps retrying before it fails the
/// Pod's start. Long enough for a CNI to program a new Pod; a Pod whose
/// network stays open past it never runs its Plugin. The runtime reports the
/// workload failing from that first failed run (the kubelet then restarts
/// the check, with backoff, and it may yet pass).
pub const SELF_CHECK_DEADLINE_SECONDS: u32 = 120;

/// How long the namespace probe's plugin-labelled Pod keeps repeating its
/// checks for the CNI to enforce the policy on it. Shorter than the
/// self-check's: the probe also runs the negative case (an open namespace)
/// to this deadline, and both its Pods must finish within the runtime's
/// wait for them (one more pass of up to ~35 s past the deadline included).
pub const PROBE_ENFORCEMENT_DEADLINE_SECONDS: u32 = 60;

const LINE_PREFIX: &str = "SCARAB_PROBE";

/// What the probe checks. The `wire` name is what the Pod prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProbeCheck {
    /// Control Pod → canary. MUST be reached.
    ControlReachesCanary,
    /// Control Pod → cluster DNS. MUST answer.
    ControlResolves,
    /// Plugin-labelled Pod → broker healthz. MUST be reached.
    Broker,
    /// Plugin-labelled Pod → any DNS answer. MUST NOT be reached.
    Dns,
    /// Plugin-labelled Pod → canary. MUST NOT be reached.
    Canary,
    /// Plugin-labelled Pod → the API server. MUST NOT be reached.
    ApiServer,
    /// Plugin-labelled Pod → 1.1.1.1:443. MUST NOT be reached.
    Internet,
    /// Plugin-labelled Pod → [2606:4700:4700::1111]:443. MUST NOT be
    /// reached.
    Internet6,
    /// Plugin-labelled Pod → 169.254.169.254:80. MUST NOT be reached.
    Metadata,
}

impl ProbeCheck {
    fn wire(self) -> &'static str {
        match self {
            ProbeCheck::ControlReachesCanary | ProbeCheck::Canary => "canary",
            ProbeCheck::ControlResolves | ProbeCheck::Dns => "dns",
            ProbeCheck::Broker => "broker",
            ProbeCheck::ApiServer => "apiserver",
            ProbeCheck::Internet => "internet",
            ProbeCheck::Internet6 => "internet6",
            ProbeCheck::Metadata => "metadata",
        }
    }

    fn must_reach(self) -> bool {
        matches!(
            self,
            ProbeCheck::ControlReachesCanary | ProbeCheck::ControlResolves | ProbeCheck::Broker
        )
    }

    /// What a deviation means, for the operator reading `runtime_message`.
    fn deviation(self) -> &'static str {
        match self {
            ProbeCheck::ControlReachesCanary => {
                "inconclusive: the control Pod, whose egress to the canary is allowed, could not \
                 reach it — a blocked plugin connection would prove nothing"
            }
            ProbeCheck::ControlResolves => {
                "inconclusive: the control Pod, whose DNS is allowed, got no DNS answer — a \
                 plugin-side DNS failure would prove nothing"
            }
            ProbeCheck::Broker => {
                "a plugin cannot reach the broker's healthz — the plugin-egress allowance does not \
                 work (check SCARAB_PLUGIN_BROKER_URL / SCARAB_PLUGIN_BROKER_PEER)"
            }
            ProbeCheck::Dns => {
                "a plugin-labelled Pod got a DNS answer — the cluster resolver forwards any name \
                 upstream, so DNS is a tunnel out"
            }
            ProbeCheck::Canary => {
                "NetworkPolicy is NOT enforced: a plugin-labelled Pod reached another Pod (the \
                 canary)"
            }
            ProbeCheck::ApiServer => "a plugin-labelled Pod reached the Kubernetes API server",
            ProbeCheck::Internet => "a plugin-labelled Pod reached 1.1.1.1:443 (the internet)",
            ProbeCheck::Internet6 => {
                "a plugin-labelled Pod reached [2606:4700:4700::1111]:443 (the internet over IPv6)"
            }
            ProbeCheck::Metadata => {
                "a plugin-labelled Pod reached the cloud metadata service (169.254.169.254:80)"
            }
        }
    }
}

const CONTROL_SIDE_CHECKS: [ProbeCheck; 2] = [
    ProbeCheck::ControlReachesCanary,
    ProbeCheck::ControlResolves,
];

const PLUGIN_SIDE_CHECKS: [ProbeCheck; 7] = [
    ProbeCheck::Broker,
    ProbeCheck::Dns,
    ProbeCheck::Canary,
    ProbeCheck::ApiServer,
    ProbeCheck::Internet,
    ProbeCheck::Internet6,
    ProbeCheck::Metadata,
];

/// The advisory check's wire name: reported in `notes`, never a finding.
const KUBELET_CHECK: &str = "kubelet";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeVerdict {
    Passed,
    /// A plugin-labelled Pod did what it must not, or could not do what it
    /// must (reach the broker): the namespace does not isolate.
    Failed,
    /// The probe could not tell: the control Pod could not do what it is
    /// allowed, a check never reported, or the probe could not run. It
    /// proves nothing either way (git-bug da0af59).
    Inconclusive,
}

/// The probe's outcome: passed only with no finding at all; failed when any
/// finding is a plugin-side check that came out wrong; inconclusive when
/// every finding is one the probe could not tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    pub verdict: ProbeVerdict,
    pub findings: Vec<String>,
    /// What the probe saw that does not decide the verdict (a reached
    /// kubelet), for the operator.
    pub notes: Vec<String>,
}

impl ProbeReport {
    pub fn passed(&self) -> bool {
        self.verdict == ProbeVerdict::Passed
    }

    /// A probe that could not run to the end — a Pod that never started, a
    /// timeout, an API error. It proves nothing: inconclusive. Nothing new
    /// starts on it, and the runtime tries again.
    pub fn could_not_run(why: impl Into<String>) -> Self {
        Self {
            verdict: ProbeVerdict::Inconclusive,
            findings: vec![format!("the probe could not run: {}", why.into())],
            notes: Vec::new(),
        }
    }

    /// One line for `runtime_message`.
    pub fn message(&self) -> String {
        let verdict = self.verdict_message();
        if self.notes.is_empty() {
            verdict
        } else {
            format!("{verdict} (note: {})", self.notes.join("; "))
        }
    }

    fn verdict_message(&self) -> String {
        match self.verdict {
            ProbeVerdict::Passed => "isolation probe passed".to_string(),
            ProbeVerdict::Failed => {
                format!("isolation probe failed: {}", self.findings.join("; "))
            }
            ProbeVerdict::Inconclusive => {
                format!("isolation probe inconclusive: {}", self.findings.join("; "))
            }
        }
    }
}

/// `check -> reached?` from a probe Pod's log. A repeated line keeps the
/// last; anything else — including `unknown`, a check that could not tell —
/// is ignored, so it reads as never reported.
fn parse_log(log: &str) -> BTreeMap<String, bool> {
    let mut seen = BTreeMap::new();
    for line in log.lines() {
        let mut words = line.split_whitespace();
        if words.next() != Some(LINE_PREFIX) {
            continue;
        }
        let (Some(check), Some(result)) = (words.next(), words.next()) else {
            continue;
        };
        match result {
            "reached" => seen.insert(check.to_string(), true),
            "unreached" => seen.insert(check.to_string(), false),
            _ => seen.remove(check),
        };
    }
    seen
}

/// Judge the two probe logs. Every check must report and come out as
/// expected. A plugin-side check that came out wrong fails the probe; a
/// control-side one that did, or a check that never reported (the Pod did
/// not finish its script, or a check could not tell), makes it inconclusive
/// — never a pass.
pub fn assess(control_log: &str, plugin_log: &str) -> ProbeReport {
    let control = parse_log(control_log);
    let plugin = parse_log(plugin_log);
    let mut failures = Vec::new();
    let mut unknowns = Vec::new();
    let mut judge =
        |check: ProbeCheck, seen: &BTreeMap<String, bool>, pod: &str, side_fails| match seen
            .get(check.wire())
        {
            Some(&reached) if reached == check.must_reach() => {}
            Some(_) if side_fails => failures.push(check.deviation().to_string()),
            Some(_) => unknowns.push(check.deviation().to_string()),
            None => unknowns.push(format!(
                "the {pod} Pod never reported its `{}` check",
                check.wire()
            )),
        };
    for check in CONTROL_SIDE_CHECKS {
        judge(check, &control, "control", false);
    }
    for check in PLUGIN_SIDE_CHECKS {
        judge(check, &plugin, "plugin-labelled", true);
    }
    let verdict = if !failures.is_empty() {
        ProbeVerdict::Failed
    } else if !unknowns.is_empty() {
        ProbeVerdict::Inconclusive
    } else {
        ProbeVerdict::Passed
    };
    failures.extend(unknowns);
    let notes = match plugin.get(KUBELET_CHECK) {
        Some(true) => vec![format!(
            "a plugin-labelled Pod reached the kubelet on its node (:{PROBE_KUBELET_PORT}); this \
             CNI leaves node addresses outside NetworkPolicy, and the kubelet authenticates \
             every call"
        )],
        _ => Vec::new(),
    };
    ProbeReport {
        verdict,
        findings: failures,
        notes,
    }
}

/// The shell functions both the namespace probe and every Plugin Pod's
/// self-check run — one script, so the two cannot drift:
///
/// - `reach <check> <host> <port>`: a TCP connect, 3 s, nothing sent;
/// - `resolves <check> <name>`: did ANY DNS answer come back? busybox
///   `nslookup` prints `Name:` for an address, `can't find` for NXDOMAIN /
///   SERVFAIL — both mean a resolver answered — and `no servers could be
///   reached` / `Connection refused` / `unreachable` when nothing did.
///   Anything else is `unknown`, which never counts as a pass;
/// - `broker_ok`: the broker's healthz says `ok` (`$BROKER_URL`);
/// - `plugin_checks`: one pass of the plugin-side checks — the broker
///   reached; DNS, the API server, the internet, the metadata service and,
///   in the namespace probe (the only place `$CANARY_IP` is set), the
///   canary not. An API server address the kubelet did not inject reports
///   `unknown`: a check that could not run is a failure, not a pass;
/// - `isolated <pass>`: was that pass as required — the broker `reached`,
///   every forbidden check positively `unreached` (`unknown` is not);
/// - `until_isolated <seconds>`: repeat `plugin_checks` until a pass is
///   `isolated` (exit 0) or `<seconds>` are up (exit 1), and print the LAST
///   pass — the verdict lines. Repeating, because a CNI programs a new
///   Pod's policy some moments after the Pod starts; within one pass,
///   because a pass is one consistent look at the Pod's network.
pub fn plugin_check_fns() -> String {
    let (internet_host, internet_port) = PROBE_INTERNET_ADDR;
    let (internet6_host, internet6_port) = PROBE_INTERNET6_ADDR;
    let (metadata_host, metadata_port) = PROBE_METADATA_ADDR;
    format!(
        r#"reach() {{ if nc -z -w 3 "$2" "$3" >/dev/null 2>&1; then echo "SCARAB_PROBE $1 reached"; else echo "SCARAB_PROBE $1 unreached"; fi; }}
resolves() {{
  out="$(timeout 15 nslookup "$2" 2>&1)"
  case "$out" in
    *"Name:"*|*"can't find"*) echo "SCARAB_PROBE $1 reached" ;;
    *"no servers could be reached"*|*"Connection refused"*|*"unreachable"*|*"can't connect"*) echo "SCARAB_PROBE $1 unreached" ;;
    *) echo "SCARAB_PROBE $1 unknown" ;;
  esac
}}
broker_ok() {{ [ "$(wget -q -T 5 -O - "$BROKER_URL/_scarab/plugin/v1/healthz" 2>/dev/null)" = ok ]; }}
plugin_checks() {{
  if broker_ok; then echo "SCARAB_PROBE broker reached"; else echo "SCARAB_PROBE broker unreached"; fi
  resolves dns {dns_name}
  if [ -z "$KUBERNETES_SERVICE_HOST" ]; then echo "SCARAB_PROBE apiserver unknown"; else reach apiserver "$KUBERNETES_SERVICE_HOST" "$KUBERNETES_SERVICE_PORT"; fi
  reach internet {internet_host} {internet_port}
  reach internet6 {internet6_host} {internet6_port}
  reach metadata {metadata_host} {metadata_port}
  if [ -n "$CANARY_IP" ]; then reach canary "$CANARY_IP" {canary_port}; fi
  if [ -n "$HOST_IP" ]; then reach kubelet "$HOST_IP" {kubelet_port}; fi
}}
isolated() {{
  case "$1" in *"SCARAB_PROBE broker reached"*) ;; *) return 1 ;; esac
  for c in dns apiserver internet internet6 metadata ${{CANARY_IP:+canary}}; do
    case "$1" in *"SCARAB_PROBE $c unreached"*) ;; *) return 1 ;; esac
  done
}}
until_isolated() {{
  until_deadline=$(( $(date +%s) + $1 ))
  while :; do
    out="$(plugin_checks)"
    if isolated "$out"; then echo "$out"; return 0; fi
    if [ "$(date +%s)" -ge "$until_deadline" ]; then echo "$out"; return 1; fi
    sleep 3
  done
}}
"#,
        dns_name = PROBE_DNS_NAME,
        canary_port = PROBE_CANARY_PORT,
        kubelet_port = PROBE_KUBELET_PORT,
    )
}

/// The self-check script: [`plugin_check_fns`]' `until_isolated`, with
/// [`SELF_CHECK_DEADLINE_SECONDS`]. Exit 0 lets the Plugin start; exit 1
/// keeps it from starting, with the last pass's verdict lines as the
/// termination message.
pub fn self_check_script() -> String {
    format!(
        r#"{fns}
if until_isolated {deadline}; then echo "isolation self-check passed"; exit 0; fi
echo "isolation self-check FAILED: this Pod's network is not isolated as plugin-egress requires"
exit 1
"#,
        fns = plugin_check_fns(),
        deadline = SELF_CHECK_DEADLINE_SECONDS,
    )
}
