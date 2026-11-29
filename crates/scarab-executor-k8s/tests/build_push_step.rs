//! The push Step of `libs/build.yaml` (`<invoke>/push`), as the compiler
//! hands it to the executor, run with the host's `/bin/sh` against a stub
//! `crane` on `PATH` that records each call. The Step holds the registry
//! credential, so what it refuses matters: a layout in the workspace that is
//! not exactly what a build wrote (issue #218), two images of one platform,
//! `--insecure` beside a registry login, a manifest, config or `index.json`
//! that grep and crane's Go JSON decoder would read differently (git-bug
//! 23a29ab), and a push with no results to check the digests against
//! (#219). Every check runs before the first registry write. One layout is
//! pushed as one image and tagged; two or more are joined under an index.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const BUILD: &str = include_str!("../../../libs/build.yaml");
/// The index digest the stub prints unless a case sets `CRANE_DIGEST`.
const PUSHED: &str = "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
/// A `given` value that removes the variable instead of setting it.
const UNSET: &str = "\u{0}unset";
/// The push Step's environment the harness sets in place of the library's
/// templates. [`script`] checks the compiled Step names each of them, and
/// no other `SCARAB_PUSH*` variable.
const PUSH_ENV: [&str; 7] = [
    "SCARAB_PUSH",
    "SCARAB_PUSH_IMAGE",
    "SCARAB_PUSH_LAYOUTS",
    "SCARAB_PUSH_LAYOUT_COUNT",
    "SCARAB_PUSH_EXTRA_TAGS",
    "SCARAB_PUSH_ARCH_TAGS",
    "SCARAB_PUSH_INSECURE",
];
const REPO: &str = "registry.example/app";

/// A JSON backslash-u escape of the code point `hex4`, written with the
/// backslash as a char so no editor or tool reads the escape on the way.
fn esc(hex4: &str) -> String {
    format!("{}u{hex4}", char::from(92u8))
}

fn config(platform: &str) -> String {
    format!(r#"{{{platform},"rootfs":{{"type":"layers","diff_ids":[]}},"config":{{}}}}"#)
}

const AMD64: &str = r#""architecture":"amd64","os":"linux""#;
const ARM64: &str = r#""os":"linux","architecture":"arm64","variant":"v8""#;
const ARM_V7: &str = r#""architecture":"arm","os":"linux","variant":"v7""#;
const ARM_V6: &str = r#""architecture":"arm","os":"linux","variant":"v6""#;

/// The first 32 hex characters of the SHA-256 of a build Step's id: the key
/// its layout's directory is named by, computed here rather than copied
/// from the build script.
fn key(step: &str) -> String {
    scarab_storage::sha256_hex(step.as_bytes())[..32].to_string()
}

/// A manifest naming the config `digest` of `size` bytes and no layers.
fn manifest_naming(digest: &str, size: usize) -> String {
    manifest_with_layers(digest, size, &[])
}

/// A manifest naming the config `digest` of `size` bytes and `layers`
/// (digest, size), compact, as crane writes JSON.
fn manifest_with_layers(digest: &str, size: usize, layers: &[(String, usize)]) -> String {
    let layers: Vec<String> = layers
        .iter()
        .map(|(d, n)| {
            format!(
                r#"{{"mediaType":"application/vnd.oci.image.layer.v1.tar","digest":"{d}","size":{n}}}"#
            )
        })
        .collect();
    format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{digest}","size":{size}}},"layers":[{}]}}"#,
        layers.join(",")
    )
}

/// [`manifest_with_layers`] indented by two spaces, one key per line, as
/// Go's `json.MarshalIndent` writes it (BuildKit's form).
fn indented_manifest(digest: &str, size: usize, layers: &[(String, usize)]) -> String {
    let layers: Vec<String> = layers
        .iter()
        .map(|(d, n)| {
            format!(
                "    {{\n      \"mediaType\": \"application/vnd.oci.image.layer.v1.tar\",\n      \"digest\": \"{d}\",\n      \"size\": {n}\n    }}"
            )
        })
        .collect();
    format!(
        "{{\n  \"schemaVersion\": 2,\n  \"mediaType\": \"application/vnd.oci.image.manifest.v1+json\",\n  \"config\": {{\n    \"mediaType\": \"application/vnd.oci.image.config.v1+json\",\n    \"digest\": \"{digest}\",\n    \"size\": {size}\n  }},\n  \"layers\": [\n{}\n  ]\n}}",
        layers.join(",\n")
    )
}

/// `index.json` as BuildKit's oci exporter writes it: one manifest, with an
/// annotation.
fn buildkit_index(digest: &str, size: usize) -> String {
    format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"{digest}","size":{size},"annotations":{{"org.opencontainers.image.created":"2026-11-25T00:00:00Z"}}}}]}}"#
    )
}

/// The `index.json` the Step writes for crane: the checked manifest alone.
fn rewritten_index(digest: &str, size: usize) -> String {
    format!(
        "{{\"schemaVersion\":2,\"mediaType\":\"application/vnd.oci.image.index.v1+json\",\"manifests\":[{{\"mediaType\":\"application/vnd.oci.image.manifest.v1+json\",\"digest\":\"{digest}\",\"size\":{size}}}]}}\n"
    )
}

/// Stores `bytes` in the layout `oci` under their digest, and returns it.
fn put(oci: &Path, bytes: &[u8]) -> String {
    let hex = scarab_storage::sha256_hex(bytes);
    std::fs::write(oci.join("blobs/sha256").join(&hex), bytes).unwrap();
    format!("sha256:{hex}")
}

/// An image layout a build left in the workspace.
struct Layout {
    /// `<workspace>/.scarab-build/<key>/oci`.
    oci: PathBuf,
    /// The manifest's digest, as the build reported it.
    digest: String,
    /// The manifest's size in bytes.
    size: usize,
}

impl Layout {
    /// Its `layouts` line: `<path> <digest>`.
    fn line(&self) -> String {
        format!("{} {}", self.oci.display(), self.digest)
    }

    /// The path of the blob `digest` in it.
    fn blob(&self, digest: &str) -> PathBuf {
        self.oci
            .join("blobs/sha256")
            .join(digest.trim_start_matches("sha256:"))
    }
}

/// The `layouts` value naming `layouts`, one line each.
fn lines(layouts: &[&Layout]) -> String {
    layouts
        .iter()
        .map(|l| l.line())
        .collect::<Vec<_>>()
        .join("\n")
}

/// `libs/build.yaml` compiled for one invoke `app` whose `with:` holds
/// `with` (YAML flow-map members).
fn compile(with: &str) -> scarab_pipeline::PipelineIr {
    scarab_pipeline::compile_with_libraries(
        &format!(
            "steps:\n  - id: app\n    invoke: lib:thulasi-ram::scarab-ci::build\n    with: {{ {with} }}\n"
        ),
        &scarab_pipeline::Libraries {
            installed: std::collections::BTreeMap::from([(
                "thulasi-ram::scarab-ci::build".to_string(),
                scarab_pipeline::InstalledLibrary {
                    content: BUILD.to_string(),
                    source: "github.com/thulasi-ram/scarab-ci//libs/build.yaml@1".into(),
                },
            )]),
            ..Default::default()
        },
    )
    .unwrap()
}

/// The push Step's `/bin/sh -c` script, with the workspace moved to `ws`
/// and its results directory to `results`. Compiled for two platforms with
/// `push: true`; the script is the same for any `with:`, only the Step's
/// env templates differ, and the harness sets that env itself.
fn script(ws: &Path, results: &Path) -> String {
    let ir = compile(
        r#"image: "registry.example/app:1", platforms: "linux/amd64,linux/arm64", push: true"#,
    );
    let step = ir.steps.iter().find(|s| s.id == "app/push").unwrap();
    for name in PUSH_ENV {
        assert!(
            step.env.iter().any(|(k, _)| k == name),
            "the push Step sets no {name}: {:?}",
            step.env
        );
    }
    for (k, _) in &step.env {
        assert!(
            !k.starts_with("SCARAB_PUSH") || PUSH_ENV.contains(&k.as_str()),
            "the harness does not set {k}"
        );
    }
    let command = &step.command;
    assert_eq!(command.len(), 3, "{command:?}");
    assert!(
        command[0].ends_with("/sh") && command[1] == "-c",
        "{command:?}"
    );
    let pinned = "root=/workspace\n";
    assert!(command[2].contains(pinned) && command[2].contains("/scarab/results"));
    command[2]
        .replace(pinned, &format!("root='{}'\n", ws.display()))
        .replace("/scarab/results", &results.display().to_string())
}

struct Harness {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    script: String,
}

/// What one run of the script did.
struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    /// crane's calls, one per line; empty when crane did not run.
    calls: Vec<String>,
}

impl Harness {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        for d in ["bin", "results", "registry", "workspace"] {
            std::fs::create_dir(base.join(d)).unwrap();
        }
        // A registry login, for the cases that give DOCKER_CONFIG.
        std::fs::write(base.join("registry/config.json"), "{}").unwrap();
        let stub = base.join("bin/crane");
        // `push <dir> <repo>@<digest>` reports the digest it was given (or
        // CRANE_PUSH_DIGEST) and keeps the index.json it was asked to push;
        // `index append` reports CRANE_DIGEST, or fails with
        // CRANE_INDEX_FAIL; `tag` fails with CRANE_TAG_FAIL.
        std::fs::write(
            &stub,
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$CRANE_LOG"
case "$1" in
  index)
    [ -z "${CRANE_INDEX_FAIL-}" ] || { echo "MANIFEST_INVALID: $*" >&2; exit 1; }
    echo "registry.example/app@$CRANE_DIGEST"
    ;;
  push)
    cat "$2/index.json" >> "$CRANE_SAW"
    echo "${3%%@*}@${CRANE_PUSH_DIGEST:-${3##*@}}"
    ;;
  tag)
    [ -z "${CRANE_TAG_FAIL-}" ] || { echo "UNAUTHORIZED: $*" >&2; exit 1; }
    ;;
  *) exit 99 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = script(&base.join("workspace"), &base.join("results"));
        Harness {
            _tmp: tmp,
            base,
            script,
        }
    }

    fn ws(&self) -> PathBuf {
        self.base.join("workspace")
    }

    /// Writes the layout the build Step `step` leaves: a config holding
    /// `platform`, a manifest naming it, both under their digests, and a
    /// BuildKit `index.json` naming the manifest.
    fn layout(&self, step: &str, platform: &str) -> Layout {
        self.layout_with(step, &config(platform), &manifest_naming)
    }

    /// An amd64 layout and an arm64/v8 one, as two build Steps leave them.
    fn two(&self) -> (Layout, Layout) {
        (
            self.layout("app/build[arch=linux/amd64]", AMD64),
            self.layout("app/build[arch=linux/arm64]", ARM64),
        )
    }

    /// [`Harness::layout`] with the config `config` and the manifest
    /// `manifest(<config digest>, <config size>)`.
    fn layout_with(
        &self,
        step: &str,
        config: &str,
        manifest: &dyn Fn(&str, usize) -> String,
    ) -> Layout {
        let oci = self.ws().join(".scarab-build").join(key(step)).join("oci");
        std::fs::create_dir_all(oci.join("blobs/sha256")).unwrap();
        std::fs::write(oci.join("oci-layout"), r#"{"imageLayoutVersion":"1.0.0"}"#).unwrap();
        let c = put(&oci, config.as_bytes());
        let m = manifest(&c, config.len());
        let digest = put(&oci, m.as_bytes());
        std::fs::write(oci.join("index.json"), buildkit_index(&digest, m.len())).unwrap();
        Layout {
            oci,
            digest,
            size: m.len(),
        }
    }

    /// [`Harness::layout_with`] with each of `layers` stored as a blob and
    /// the manifest `manifest(<config digest>, <config size>, <layers>)`.
    fn layout_layers(
        &self,
        step: &str,
        config: &str,
        layers: &[&[u8]],
        manifest: &dyn Fn(&str, usize, &[(String, usize)]) -> String,
    ) -> Layout {
        let oci = self.ws().join(".scarab-build").join(key(step)).join("oci");
        std::fs::create_dir_all(oci.join("blobs/sha256")).unwrap();
        let named: Vec<(String, usize)> = layers.iter().map(|b| (put(&oci, b), b.len())).collect();
        self.layout_with(step, config, &|c, n| manifest(c, n, &named))
    }

    /// Runs the script with the given env over the defaults (push true, to
    /// `registry.example/app:1`, not insecure, not a fork, no registry
    /// login, no layouts); a value of [`UNSET`] removes the variable.
    /// Unless a case gives `SCARAB_PUSH_LAYOUT_COUNT`, it is set as the
    /// library renders it, one per build Step: the number of lines of
    /// `SCARAB_PUSH_LAYOUTS` that are not empty (a build with no layout
    /// renders a line too), and at least one.
    fn ran(&self, given: &[(&str, &str)]) -> Ran {
        let log = self.base.join("called");
        let _ = std::fs::remove_file(&log);
        let _ = std::fs::remove_file(self.saw_path());
        let _ = std::fs::remove_file(self.base.join("results/push.json"));
        let path = format!(
            "{}:{}",
            self.base.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", &self.script, "scarab-push"])
            .current_dir(&self.base)
            .env_remove("DOCKER_CONFIG")
            .env("PATH", path)
            .env("CRANE_LOG", &log)
            .env("CRANE_SAW", self.saw_path())
            .env("CRANE_DIGEST", PUSHED)
            .env("SCARAB_PUSH", "true")
            .env("SCARAB_PUSH_IMAGE", "registry.example/app:1")
            .env("SCARAB_PUSH_INSECURE", "false")
            .env("SCARAB_FORK_PR", "false");
        for name in [
            "CRANE_PUSH_DIGEST",
            "CRANE_INDEX_FAIL",
            "CRANE_TAG_FAIL",
            "SCARAB_PUSH_LAYOUTS",
            "SCARAB_PUSH_EXTRA_TAGS",
            "SCARAB_PUSH_ARCH_TAGS",
            "SCARAB_PUSH_LAYOUT_COUNT",
            "SCARAB_STEP",
        ] {
            cmd.env_remove(name);
        }
        if !given.iter().any(|(k, _)| *k == "SCARAB_PUSH_LAYOUT_COUNT") {
            let layouts = given
                .iter()
                .rev()
                .find(|(k, _)| *k == "SCARAB_PUSH_LAYOUTS")
                .map_or("", |(_, v)| *v);
            let builds = layouts.lines().filter(|l| !l.is_empty()).count().max(1);
            cmd.env("SCARAB_PUSH_LAYOUT_COUNT", builds.to_string());
        }
        for (name, value) in given {
            if *value == UNSET {
                cmd.env_remove(name);
            } else {
                cmd.env(name, value);
            }
        }
        let out = cmd.output().unwrap();
        Ran {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            calls: std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect(),
        }
    }

    fn saw_path(&self) -> PathBuf {
        self.base.join("saw")
    }

    /// The `index.json`s crane was asked to push, one after another.
    fn saw(&self) -> String {
        std::fs::read_to_string(self.saw_path()).unwrap_or_default()
    }

    fn result(&self) -> Option<serde_json::Value> {
        let text = std::fs::read_to_string(self.base.join("results/push.json")).ok()?;
        Some(serde_json::from_str(&text).unwrap())
    }

    /// Whether anything is at `.scarab-build` in the workspace.
    fn build_dir_kept(&self) -> bool {
        std::fs::symlink_metadata(self.ws().join(".scarab-build")).is_ok()
    }
}

/// The calls of `ran` that write a tag.
fn tags(ran: &Ran) -> Vec<&str> {
    ran.calls
        .iter()
        .filter(|c| c.starts_with("tag "))
        .map(String::as_str)
        .collect()
}

// ---------------------------------------------------------------------------
// The library as the compiler makes it.
// ---------------------------------------------------------------------------

/// One build Step per value of `platforms` (`native` by default) and one
/// push Step, which holds the registry credential and is not sandboxed.
#[test]
fn the_library_compiles_one_build_step_per_platform_and_one_push_step() {
    for (with, want) in [
        (
            r#"image: "registry.example/app:1""#,
            &["app/build[arch=native]", "app/push"][..],
        ),
        (
            r#"image: "registry.example/app:1", platforms: "linux/arm64""#,
            &["app/build[arch=linux/arm64]", "app/push"][..],
        ),
        (
            r#"image: "registry.example/app:1", platforms: "linux/amd64 linux/arm64""#,
            &[
                "app/build[arch=linux/amd64]",
                "app/build[arch=linux/arm64]",
                "app/push",
            ][..],
        ),
    ] {
        let ir = compile(with);
        let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, want, "{with}");
        for s in &ir.steps {
            let push = s.id == "app/push";
            assert_eq!(s.registry_auth, push, "{}", s.id);
            assert_eq!(
                s.sandbox(),
                (!push).then_some(scarab_pipeline::Sandbox::RootlessBuildkit),
                "{}",
                s.id
            );
        }
    }
}

/// The push Step's env as the scheduler renders it: one `<layout> <digest>`
/// line per build Step, from its `image` result, in the order of
/// `platforms`, and the number of build Steps; a build whose result names
/// no layout gives a line the script refuses. `push` reaches the Step as
/// `true` or `false`.
#[test]
fn the_push_steps_env_names_one_layout_per_build() {
    let render = |with: &str, results: &scarab_pipeline::Results| {
        let ir = compile(with);
        let s = ir.steps.iter().find(|s| s.id == "app/push").unwrap();
        let rendered = scarab_pipeline::render(
            scarab_pipeline::Templates {
                image: &s.image,
                command: &s.command,
                env: &s.env,
            },
            s.scope.as_ref(),
            &s.matrix_values,
            scarab_pipeline::Facts::Launch {
                params: &Default::default(),
                declared: &[],
                results,
                event: &Default::default(),
            },
        )
        .expect("the push Step renders");
        let env: std::collections::BTreeMap<String, String> = rendered.env.into_iter().collect();
        env
    };
    let image = |platform: &str, layout: bool| {
        let step = format!("app/build[arch={platform}]");
        let mut result = serde_json::json!({
            "containerimage.digest": format!("sha256:{}", key(&step).repeat(2)),
            "digest": format!("sha256:{}", key(&step).repeat(2)),
        });
        if layout {
            result["layout"] = format!("/workspace/.scarab-build/{}/oci", key(&step)).into();
        }
        (
            step,
            std::collections::BTreeMap::from([("image".to_string(), result)]),
        )
    };
    let line = |platform: &str| {
        let k = key(&format!("app/build[arch={platform}]"));
        format!("/workspace/.scarab-build/{k}/oci sha256:{}", k.repeat(2))
    };

    let two =
        r#"image: "registry.example/app:1", platforms: "linux/amd64,linux/arm64", push: true"#;
    let env = render(
        two,
        &[image("linux/arm64", true), image("linux/amd64", true)]
            .into_iter()
            .collect(),
    );
    assert_eq!(
        env["SCARAB_PUSH_LAYOUTS"],
        format!("{}\n{}", line("linux/amd64"), line("linux/arm64"))
    );
    assert_eq!(env["SCARAB_PUSH_LAYOUT_COUNT"], "2");
    assert_eq!(env["SCARAB_PUSH"], "true");
    assert_eq!(env["SCARAB_PUSH_IMAGE"], "registry.example/app:1");

    let env = render(
        two,
        &[image("linux/amd64", true), image("linux/arm64", false)]
            .into_iter()
            .collect(),
    );
    assert_eq!(
        env["SCARAB_PUSH_LAYOUTS"],
        format!("{}\n(linux/arm64 wrote no layout)", line("linux/amd64"))
    );

    let env = render(
        r#"image: "registry.example/app:1", push: true"#,
        &[image("native", true)].into_iter().collect(),
    );
    assert_eq!(env["SCARAB_PUSH_LAYOUTS"], line("native"));
    assert_eq!(env["SCARAB_PUSH_LAYOUT_COUNT"], "1");

    // `push` defaults to false, and a build that kept its image in
    // BuildKit reports no layout.
    let env = render(
        r#"image: "registry.example/app:1""#,
        &[image("native", false)].into_iter().collect(),
    );
    assert_eq!(env["SCARAB_PUSH"], "false");
    assert_eq!(env["SCARAB_PUSH_LAYOUTS"], "(native wrote no layout)");
}

// ---------------------------------------------------------------------------
// One layout: one image, pushed by digest and tagged.
// ---------------------------------------------------------------------------

/// One layout (one platform, `native` included) is one image: pushed by
/// digest, then tagged with `image`'s tag, then with each extra tag, all on
/// the image's digest. No index is pushed and no arch tag is written,
/// whatever `arch_tags` says. crane is asked to push an `index.json` naming
/// only the checked manifest, the `push` result is the image's reference
/// and digest, and the layout is removed from the workspace after.
#[test]
fn one_layout_is_pushed_by_digest_then_tagged_then_extra_tagged() {
    let h = Harness::new();
    let l = h.layout("app/build[arch=native]", ARM64);
    let ran = h.ran(&[
        ("SCARAB_PUSH_LAYOUTS", &l.line()),
        ("SCARAB_PUSH_LAYOUT_COUNT", "1"),
        ("SCARAB_PUSH_EXTRA_TAGS", "latest stable"),
        ("SCARAB_PUSH_ARCH_TAGS", "true"),
    ]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    let d = &l.digest;
    assert_eq!(
        ran.calls,
        [
            format!("push {} {REPO}@{d}", l.oci.display()),
            format!("tag {REPO}@{d} 1"),
            format!("tag {REPO}@{d} latest"),
            format!("tag {REPO}@{d} stable"),
        ]
    );
    assert_eq!(h.saw(), rewritten_index(d, l.size));
    assert_eq!(
        h.result().expect("the push result"),
        serde_json::json!({ "ref": format!("{REPO}@{d}"), "digest": d })
    );
    assert!(!h.build_dir_kept(), "the layout is removed");
}

/// With `push: false` the builds kept their images in BuildKit: the Step
/// exits 0 before it reads any other input, crane never runs, no `push`
/// result is written, and the workspace is left as it is.
#[test]
fn push_false_pushes_nothing_and_leaves_the_workspace() {
    let h = Harness::new();
    let l = h.layout("app/build[arch=native]", AMD64);
    let index = std::fs::read(l.oci.join("index.json")).unwrap();
    for layouts in [l.line(), "../../etc oops".to_string()] {
        let ran = h.ran(&[
            ("SCARAB_PUSH", "false"),
            ("SCARAB_PUSH_LAYOUTS", &layouts),
            ("SCARAB_PUSH_IMAGE", ""),
        ]);
        assert_eq!(ran.code, Some(0), "{layouts}: {}", ran.stderr);
        assert_eq!(
            ran.stdout.trim_end(),
            "scarab: push is false; nothing is pushed"
        );
        assert!(ran.calls.is_empty(), "crane ran: {:?}", ran.calls);
        assert!(h.result().is_none());
        assert_eq!(std::fs::read(l.oci.join("index.json")).unwrap(), index);
    }
    // Unset, `push` is false too.
    let ran = h.ran(&[("SCARAB_PUSH", UNSET), ("SCARAB_PUSH_LAYOUTS", &l.line())]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(ran.calls.is_empty(), "crane ran: {:?}", ran.calls);
    assert!(h.build_dir_kept());
}

/// `push` is `true` or `false`; anything else exits 2 before crane runs.
#[test]
fn a_push_that_is_not_true_or_false_is_refused() {
    let h = Harness::new();
    let l = h.layout("app/build[arch=native]", AMD64);
    for push in ["yes", "", "TRUE", "1"] {
        let ran = h.ran(&[("SCARAB_PUSH", push), ("SCARAB_PUSH_LAYOUTS", &l.line())]);
        assert_eq!(ran.code, Some(2), "{push:?}: {}", ran.stderr);
        assert!(
            ran.stderr.contains(&format!(
                "scarab: push refused: push must be true or false, not {push}"
            )),
            "{push:?}: {}",
            ran.stderr
        );
        assert!(ran.calls.is_empty(), "{push:?}: crane ran: {:?}", ran.calls);
        assert!(h.build_dir_kept());
    }
}

/// An `image` with no tag is pushed to `latest`, as crane reads it: the
/// one image is tagged `latest`, and an index is pushed to the reference as
/// given with arch tags `latest-<arch>`. An `image` naming a digest is
/// refused before crane runs.
#[test]
fn an_image_with_no_tag_is_latest_and_one_with_a_digest_is_refused() {
    for (image, repo) in [
        ("registry.example/app", REPO),
        ("registry.example:5000/app", "registry.example:5000/app"),
    ] {
        let h = Harness::new();
        let l = h.layout("app/build[arch=native]", AMD64);
        let ran = h.ran(&[
            ("SCARAB_PUSH_LAYOUTS", &l.line()),
            ("SCARAB_PUSH_IMAGE", image),
        ]);
        assert_eq!(ran.code, Some(0), "{image}: {}", ran.stderr);
        let d = &l.digest;
        assert_eq!(
            ran.calls,
            [
                format!("push {} {repo}@{d}", l.oci.display()),
                format!("tag {repo}@{d} latest"),
            ],
            "{image}"
        );
    }

    let h = Harness::new();
    let (one, two) = h.two();
    let ran = h.ran(&[
        ("SCARAB_PUSH_LAYOUTS", &lines(&[&one, &two])),
        ("SCARAB_PUSH_IMAGE", REPO),
    ]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(
        ran.calls[2..],
        [
            format!(
                "index append -m {REPO}@{} -m {REPO}@{} -t {REPO}:latest",
                one.digest, two.digest
            ),
            format!("tag {REPO}@{} latest-amd64", one.digest),
            format!("tag {REPO}@{} latest-arm64", two.digest),
        ]
    );

    let h = Harness::new();
    let l = h.layout("app/build[arch=native]", AMD64);
    let hex = "c".repeat(64);
    for image in [
        format!("{REPO}@sha256:{hex}"),
        format!("{REPO}:1@sha256:{hex}"),
    ] {
        let ran = h.ran(&[
            ("SCARAB_PUSH_LAYOUTS", &l.line()),
            ("SCARAB_PUSH_IMAGE", &image),
        ]);
        assert_eq!(ran.code, Some(2), "{image}: {}", ran.stderr);
        assert!(
            ran.stderr
                .contains("is not an image reference with no digest"),
            "{image}: {}",
            ran.stderr
        );
        assert!(ran.calls.is_empty(), "{image}: crane ran: {:?}", ran.calls);
    }
}

/// One image gets no arch tag, so its architecture and variant need not be
/// ones the Step tags: an image of `sparc64`, or of arm64/v9, is pushed and
/// tagged alone. The same layout beside a second one, in an index, is
/// refused before any registry write.
#[test]
fn one_image_of_an_architecture_the_index_would_refuse_is_pushed() {
    for platform in [
        r#""architecture":"sparc64","os":"linux""#,
        r#""architecture":"arm64","os":"linux","variant":"v9""#,
    ] {
        let h = Harness::new();
        let l = h.layout("app/build[arch=native]", platform);
        let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &l.line())]);
        assert_eq!(ran.code, Some(0), "{platform}: {}", ran.stderr);
        assert_eq!(
            ran.calls,
            [
                format!("push {} {REPO}@{}", l.oci.display(), l.digest),
                format!("tag {REPO}@{} 1", l.digest),
            ],
            "{platform}"
        );

        let h = Harness::new();
        let one = h.layout("app/build[arch=linux/amd64]", AMD64);
        let odd = h.layout("app/build[arch=linux/arm64]", platform);
        let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &lines(&[&one, &odd]))]);
        assert_eq!(ran.code, Some(2), "{platform}: {}", ran.stderr);
        assert!(
            ran.stderr
                .contains("an architecture or variant this step does not tag"),
            "{platform}: {}",
            ran.stderr
        );
        assert!(
            ran.calls.is_empty(),
            "{platform}: crane ran: {:?}",
            ran.calls
        );
    }
}

/// The layout comes from the `layouts` line, never from this Step's id: an
/// unrelated SCARAB_STEP changes nothing.
#[test]
fn with_results_the_path_ignores_scarab_step() {
    let h = Harness::new();
    let l = h.layout("app/build[arch=native]", AMD64);
    let ran = h.ran(&[
        ("SCARAB_PUSH_LAYOUTS", &l.line()),
        ("SCARAB_STEP", "other/thing"),
    ]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(
        ran.calls[0],
        format!("push {} {REPO}@{}", l.oci.display(), l.digest)
    );
    assert!(h.result().is_some());
}

// ---------------------------------------------------------------------------
// Two or more layouts: an index.
// ---------------------------------------------------------------------------

/// Two layouts, amd64 and arm64/v8, and two extra tags: every image is
/// pushed by digest into the index's repository, then joined under the
/// target tag, then tagged per architecture (arm64/v8 is arm64, so its tag
/// has no variant), then the index is tagged with each extra tag, in that
/// order: until the index is pushed nothing is tagged. crane is asked to
/// push an `index.json` naming only the checked manifest, and the layouts
/// are removed from the workspace after.
#[test]
fn layouts_are_pushed_by_digest_then_indexed_then_arch_tagged_then_extra_tagged() {
    let h = Harness::new();
    let (one, two) = h.two();
    let ran = h.ran(&[
        (
            "SCARAB_PUSH_LAYOUTS",
            &format!("{}\n{}\n", one.line(), two.line()),
        ),
        ("SCARAB_PUSH_LAYOUT_COUNT", "2"),
        ("SCARAB_PUSH_EXTRA_TAGS", "latest stable"),
    ]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    let (d1, d2) = (&one.digest, &two.digest);
    assert_eq!(
        ran.calls,
        [
            format!("push {} {REPO}@{d1}", one.oci.display()),
            format!("push {} {REPO}@{d2}", two.oci.display()),
            format!("index append -m {REPO}@{d1} -m {REPO}@{d2} -t {REPO}:1"),
            format!("tag {REPO}@{d1} 1-amd64"),
            format!("tag {REPO}@{d2} 1-arm64"),
            format!("tag {REPO}@{PUSHED} latest"),
            format!("tag {REPO}@{PUSHED} stable"),
        ]
    );
    assert_eq!(
        h.saw(),
        format!(
            "{}{}",
            rewritten_index(d1, one.size),
            rewritten_index(d2, two.size)
        )
    );
    let result = h.result().expect("the push result");
    assert_eq!(
        result,
        serde_json::json!({ "ref": format!("{REPO}@{PUSHED}"), "digest": PUSHED })
    );
    assert!(!h.build_dir_kept(), "the layouts are removed");
}

/// crane decodes every config again when it pushes the index, so `index
/// append` is the last call that can fail on content. When it fails, the
/// Step fails with the images pushed by digest only: no arch tag and no
/// extra tag has moved, and there is no result.
#[test]
fn a_failed_index_append_moves_no_tag() {
    let h = Harness::new();
    let (one, two) = h.two();
    let ran = h.ran(&[
        ("SCARAB_PUSH_LAYOUTS", &lines(&[&one, &two])),
        ("SCARAB_PUSH_EXTRA_TAGS", "latest"),
        ("CRANE_INDEX_FAIL", "1"),
    ]);
    assert_ne!(ran.code, Some(0), "{}", ran.stderr);
    let verbs: Vec<&str> = ran
        .calls
        .iter()
        .map(|c| c.split(' ').next().unwrap())
        .collect();
    assert_eq!(verbs, ["push", "push", "index"], "{:?}", ran.calls);
    assert!(h.result().is_none());
}

/// `insecure` adds `--insecure` to every crane call when the Step holds no
/// registry login, for one image and for an index, and is refused (exit 2)
/// before crane runs when it holds one, since `--insecure` also skips TLS
/// verification.
#[test]
fn insecure_reaches_every_crane_call_and_is_refused_beside_a_login() {
    let login = |h: &Harness| h.base.join("registry").display().to_string();
    for count in [1, 2] {
        let h = Harness::new();
        let (one, two) = h.two();
        let layouts = if count == 1 {
            one.line()
        } else {
            lines(&[&one, &two])
        };
        let ran = h.ran(&[
            ("SCARAB_PUSH_LAYOUTS", &layouts),
            ("SCARAB_PUSH_INSECURE", "true"),
        ]);
        assert_eq!(ran.code, Some(0), "{count}: {}", ran.stderr);
        // push, tag; or push, push, index append, two arch tags.
        assert_eq!(ran.calls.len(), if count == 1 { 2 } else { 5 }, "{count}");
        assert!(
            ran.calls.iter().all(|c| c.ends_with(" --insecure")),
            "{count}: {:?}",
            ran.calls
        );
        // The layouts were removed; put them back.
        let (one, two) = h.two();
        let layouts = if count == 1 {
            one.line()
        } else {
            lines(&[&one, &two])
        };
        let ran = h.ran(&[
            ("SCARAB_PUSH_LAYOUTS", &layouts),
            ("SCARAB_PUSH_INSECURE", "true"),
            ("DOCKER_CONFIG", &login(&h)),
        ]);
        assert_eq!((ran.code, ran.calls.len()), (Some(2), 0), "{count}");
        assert!(
            ran.stderr
                .contains("insecure is refused when the step holds a registry login"),
            "{count}: {}",
            ran.stderr
        );
        // The same login without insecure pushes, over TLS.
        let ran = h.ran(&[
            ("SCARAB_PUSH_LAYOUTS", &layouts),
            ("DOCKER_CONFIG", &login(&h)),
        ]);
        assert_eq!(ran.code, Some(0), "{count}: {}", ran.stderr);
        assert!(
            ran.calls.iter().all(|c| !c.contains("--insecure")),
            "{count}: {:?}",
            ran.calls
        );
    }
}

/// With two or more images each config's platform is read for the index:
/// a config that names no architecture gives no platform, and one that
/// names `os` twice (a label called `os`) is refused rather than guessed
/// at. Each exits 2 before any registry write, as the first or the second
/// of two. One image is pushed without its platform being read, so the
/// same configs push.
#[test]
fn the_step_refuses_a_config_it_cannot_read_a_platform_from() {
    for (config, why) in [
        (
            r#"{"os":"linux","rootfs":{}}"#,
            "names no os or architecture",
        ),
        (
            r#"{"architecture":"arm64","os":"linux","config":{"Labels":{"os":"windows"}}}"#,
            "names \"os\" more than once",
        ),
    ] {
        for second in [false, true] {
            let h = Harness::new();
            let one = h.layout("app/build[arch=linux/amd64]", AMD64);
            let l = h.layout_with("app/build[arch=linux/arm64]", config, &manifest_naming);
            let layouts = if second {
                lines(&[&one, &l])
            } else {
                lines(&[&l, &one])
            };
            let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &layouts)]);
            assert_eq!(ran.code, Some(2), "{config} {second}: {}", ran.stderr);
            assert!(
                ran.stderr.contains(why),
                "{config} {second}: {}",
                ran.stderr
            );
            assert!(ran.calls.is_empty(), "{config}: crane ran: {:?}", ran.calls);
        }

        let h = Harness::new();
        let l = h.layout_with("app/build[arch=native]", config, &manifest_naming);
        let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &l.line())]);
        assert_eq!(ran.code, Some(0), "{config}: {}", ran.stderr);
        assert_eq!(
            ran.calls,
            [
                format!("push {} {REPO}@{}", l.oci.display(), l.digest),
                format!("tag {REPO}@{} 1", l.digest),
            ],
            "{config}"
        );
    }
}

/// One image pushes whatever its config holds beside its platform: a label
/// named `architecture` (Red Hat's UBI images carry one), a `CMD` naming
/// `os`, and a history line with a `\u` escape (`RUN printf 'A'` writes
/// one). Its bytes are still checked: the config must hash to its digest.
/// The same configs, joined under an index, are refused before any write,
/// since there the platform is read.
#[test]
fn one_image_pushes_a_config_whose_platform_cannot_be_read() {
    let escaped = format!(
        r#"{{"architecture":"amd64","os":"linux","history":[{{"created_by":"RUN printf '{}'"}}]}}"#,
        esc("0041")
    );
    for config in [
        r#"{"architecture":"amd64","os":"linux","config":{"Labels":{"architecture":"x86_64"}}}"#
            .to_string(),
        r#"{"architecture":"amd64","os":"linux","config":{"Cmd":["os"]}}"#.to_string(),
        escaped,
    ] {
        let h = Harness::new();
        let l = h.layout_with("app/build[arch=native]", &config, &manifest_naming);
        let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &l.line())]);
        assert_eq!(ran.code, Some(0), "{config}: {}", ran.stderr);
        assert_eq!(
            ran.calls,
            [
                format!("push {} {REPO}@{}", l.oci.display(), l.digest),
                format!("tag {REPO}@{} 1", l.digest),
            ],
            "{config}"
        );
        assert_eq!(h.result().expect("the push result")["digest"], l.digest);

        let h = Harness::new();
        let one = h.layout("app/build[arch=linux/arm64]", ARM64);
        let l = h.layout_with("app/build[arch=linux/amd64]", &config, &manifest_naming);
        let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &lines(&[&l, &one]))]);
        assert_eq!(ran.code, Some(2), "{config}: {}", ran.stderr);
        assert!(ran.calls.is_empty(), "{config}: crane ran: {:?}", ran.calls);

        // A config whose bytes changed after the manifest named it is
        // refused for one image too.
        let h = Harness::new();
        let l = h.layout_with("app/build[arch=native]", &config, &manifest_naming);
        let c = scarab_storage::sha256_hex(config.as_bytes());
        std::fs::write(l.blob(&format!("sha256:{c}")), "{}").unwrap();
        let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &l.line())]);
        assert_eq!(ran.code, Some(2), "{config}: {}", ran.stderr);
        assert!(
            ran.stderr.contains("does not hash to its digest"),
            "{config}: {}",
            ran.stderr
        );
        assert!(ran.calls.is_empty(), "{config}: crane ran: {:?}", ran.calls);
    }
}

/// A layout that already holds `index.json.scarab` (a file or a directory
/// a Dockerfile `RUN` left), where the Step writes its own index.json
/// before pushing, is refused before any registry write: as the only
/// layout, and as the second of two, where the first would otherwise be
/// pushed already.
#[test]
fn a_layout_holding_index_json_scarab_is_refused_before_any_write() {
    for dir in [false, true] {
        for second in [false, true] {
            let h = Harness::new();
            let (one, two) = h.two();
            let bad = if second { &two } else { &one };
            let at = bad.oci.join("index.json.scarab");
            if dir {
                std::fs::create_dir(&at).unwrap();
            } else {
                std::fs::write(&at, "{}").unwrap();
            }
            let layouts = if second {
                lines(&[&one, &two])
            } else {
                one.line()
            };
            let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &layouts)]);
            assert_eq!(ran.code, Some(2), "{dir} {second}: {}", ran.stderr);
            assert!(
                ran.stderr.contains("already holds index.json.scarab"),
                "{dir} {second}: {}",
                ran.stderr
            );
            assert!(
                ran.calls.is_empty(),
                "{dir} {second}: crane ran: {:?}",
                ran.calls
            );
            assert!(h.result().is_none());
        }
    }
}

/// A `crane tag` that fails after the image was pushed fails the Step, and
/// no `push` result is written: the image is not reachable by its tag.
#[test]
fn a_failed_tag_of_one_image_fails_the_step_with_no_result() {
    let h = Harness::new();
    let l = h.layout("app/build[arch=native]", AMD64);
    let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &l.line()), ("CRANE_TAG_FAIL", "1")]);
    assert_ne!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(
        ran.calls,
        [
            format!("push {} {REPO}@{}", l.oci.display(), l.digest),
            format!("tag {REPO}@{} 1", l.digest),
        ]
    );
    assert!(h.result().is_none(), "a push result was written");
}

/// The script holds the inputs to their `validate:` rules on its own: each
/// of these exits 2 before crane runs, and writes nothing in the results
/// directory.
#[test]
fn the_step_refuses_inputs_outside_their_rules_before_crane_runs() {
    let h = Harness::new();
    let (one, two) = h.two();
    let both = lines(&[&one, &two]);
    let long_tag = format!("registry.example/app:{}", "t".repeat(129));
    for given in [
        // The target: a digest, a flag, a ','.
        vec![(
            "SCARAB_PUSH_IMAGE",
            "registry.example/app@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
        )],
        vec![("SCARAB_PUSH_IMAGE", "--insecure")],
        vec![("SCARAB_PUSH_IMAGE", "registry.example/app:1,x")],
        vec![("SCARAB_PUSH_IMAGE", "")],
        vec![("SCARAB_PUSH_INSECURE", "yes")],
        // The target's tag: a leading '.', over 128 characters, a '+'.
        vec![("SCARAB_PUSH_IMAGE", "registry.example/app:.1")],
        vec![("SCARAB_PUSH_IMAGE", long_tag.as_str())],
        vec![("SCARAB_PUSH_IMAGE", "registry.example/app:1+x")],
        // Empty, '.' and '..' path segments.
        vec![("SCARAB_PUSH_IMAGE", "example.test/../other:v1")],
        vec![("SCARAB_PUSH_IMAGE", "example.test//app:1")],
        vec![("SCARAB_PUSH_IMAGE", "example.test/./app:1")],
        // arch_tags is a boolean.
        vec![("SCARAB_PUSH_ARCH_TAGS", "yes")],
    ] {
        for layouts in [one.line(), both.clone()] {
            let mut all = vec![("SCARAB_PUSH_LAYOUTS", layouts.as_str())];
            all.extend_from_slice(&given);
            let ran = h.ran(&all);
            assert_eq!(
                (ran.code, ran.calls.len()),
                (Some(2), 0),
                "{given:?}: {}",
                ran.stderr
            );
            assert!(
                ran.stderr.starts_with("scarab: push refused: "),
                "{given:?}: {}",
                ran.stderr
            );
        }
    }
    assert_eq!(
        std::fs::read_dir(h.base.join("results")).unwrap().count(),
        0,
        "no file written in the results directory"
    );
    assert!(h.build_dir_kept());
}

/// A fork pull request's builds write no layout, so the push Step's
/// `layouts` holds only placeholders or line breaks. A fork's Step then
/// pushes nothing and exits 0; a Run that is not a fork's fails on line
/// breaks alone (exit 2), before crane runs.
#[test]
fn a_fork_with_no_layouts_pushes_nothing_and_a_non_fork_fails() {
    let h = Harness::new();
    for layouts in ["", "\n", "\n\n"] {
        for fork in ["true", ""] {
            let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", layouts), ("SCARAB_FORK_PR", fork)]);
            assert_eq!(
                (ran.code, ran.calls.len()),
                (Some(0), 0),
                "{layouts:?} {fork:?}"
            );
            assert!(h.result().is_none());
        }
        let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", layouts)]);
        assert_eq!((ran.code, ran.calls.len()), (Some(2), 0), "{layouts:?}");
        assert!(
            ran.stderr.contains("layouts names no image"),
            "{layouts:?}: {}",
            ran.stderr
        );
        assert!(h.result().is_none());
    }
}

// Attack: a process a Dockerfile RUN left behind writes a layout's manifest
// or config so that grep and crane's Go JSON decoder read different things:
// a manifest whose `manifests` key is spelled in another case (crane would
// read an index), or a config whose real `os` key is escaped, upper-cased
// or spelled with U+017F beside a decoy `os` label (the platform check
// would read the label). Safe outcome: exit 2 before any registry write,
// and no result.
#[test]
fn the_step_refuses_a_manifest_or_config_crane_would_read_differently() {
    let decoy = |key: &str| {
        format!(
            r#"{{"architecture":"arm64","{key}":"windows","rootfs":{{"type":"layers","diff_ids":[]}},"config":{{"Labels":{{"os":"linux"}}}}}}"#
        )
    };
    let index_manifest = |key: &'static str| {
        move |_: &str, _: usize| {
            format!(
                r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","{key}":[]}}"#
            )
        }
    };
    type Make = Box<dyn Fn(&Harness) -> Layout>;
    let step = "app/build[arch=linux/arm64]";
    let rows: Vec<(&str, Make, &str)> = vec![
        (
            "an index manifest",
            Box::new(move |h: &Harness| {
                h.layout_with(step, &config(ARM64), &index_manifest("manifests"))
            }),
            "holds an index, not one image",
        ),
        (
            "an index manifest with a Manifests key",
            Box::new(move |h: &Harness| {
                h.layout_with(step, &config(ARM64), &index_manifest("Manifests"))
            }),
            "holds an index, not one image",
        ),
        (
            "an escaped os key",
            Box::new(move |h: &Harness| {
                h.layout_with(step, &decoy(&format!("o{}", esc("0073"))), &manifest_naming)
            }),
            "spells a name with a \\u escape",
        ),
        (
            "an OS key",
            Box::new(move |h: &Harness| h.layout_with(step, &decoy("OS"), &manifest_naming)),
            "names \"os\" more than once",
        ),
        (
            "an os key spelled with U+017F",
            Box::new(move |h: &Harness| h.layout_with(step, &decoy("o\u{17f}"), &manifest_naming)),
            "holds a letter that JSON decoders read as s or k",
        ),
    ];
    for (what, make, why) in &rows {
        let h = Harness::new();
        let one = h.layout("app/build[arch=linux/amd64]", AMD64);
        let l = make(&h);
        let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &lines(&[&one, &l]))]);
        assert_eq!(ran.code, Some(2), "{what}: {}", ran.stderr);
        assert!(ran.stderr.contains(why), "{what}: {}", ran.stderr);
        assert!(ran.calls.is_empty(), "{what}: crane ran: {:?}", ran.calls);
        assert!(h.result().is_none(), "{what}");
    }
}

// Attack: a process a Dockerfile RUN left behind rewrites index.json so that
// grep finds the built manifest in a decoy top-level "digest" while crane's
// Go decoder, which matches keys in any case, decodes \u escapes and folds
// U+017F onto "s", reads another manifest from the descriptor: a "Digest"
// key, a "digest" key, a "digeſt" key. Safe outcome: exit 2 before
// crane runs, and no `push` result.
#[test]
fn an_index_json_crane_would_read_differently_is_refused() {
    let h = Harness::new();
    let other = format!("sha256:{}", scarab_storage::sha256_hex(b"[]"));
    for (what, key, why) in [
        (
            "a Digest key",
            "Digest".to_string(),
            "does not name exactly one image",
        ),
        (
            "an escaped digest key",
            format!("di{}est", esc("0067")),
            "holds a backslash",
        ),
        (
            "a non-ASCII digest key",
            "dige\u{17f}t".to_string(),
            "holds a byte that is not printable ASCII",
        ),
    ] {
        let l = h.layout("app/build[arch=native]", AMD64);
        put(&l.oci, b"[]");
        std::fs::write(
            l.oci.join("index.json"),
            format!(
                r#"{{"schemaVersion":2,"manifests":[{{"mediaType":"application/vnd.oci.image.manifest.v1+json","{key}":"{other}","size":2}}],"digest":"{}"}}"#,
                l.digest
            ),
        )
        .unwrap();
        let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &l.line())]);
        assert_eq!(ran.code, Some(2), "{what}: {}", ran.stderr);
        assert!(ran.stderr.contains(why), "{what}: {}", ran.stderr);
        assert!(ran.calls.is_empty(), "{what}: crane ran: {:?}", ran.calls);
        assert!(h.result().is_none(), "{what}");
    }
}

/// What image builders write is not refused: Go's encoder escapes `&`, `<`
/// and `>` as backslash-u escapes (a `RUN a && b` in the history), and a
/// label may hold any UTF-8 text.
#[test]
fn the_step_pushes_layouts_whose_config_holds_escaped_html_and_utf8() {
    let h = Harness::new();
    let (amp, lt, gt) = (esc("0026"), esc("003c"), esc("003e"));
    let one = h.layout("app/build[arch=linux/amd64]", AMD64);
    let l = h.layout_with(
        "app/build[arch=linux/arm64]",
        &format!(
            r#"{{"architecture":"arm64","os":"linux","config":{{"Labels":{{"maintainer":"José {lt}jose@example.com{gt}"}}}},"history":[{{"created_by":"RUN apt-get update {amp}{amp} apt-get install -y curl"}}],"rootfs":{{"type":"layers","diff_ids":[]}}}}"#
        ),
        &manifest_naming,
    );
    let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &lines(&[&one, &l]))]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(h.result().is_some());
}

/// A reference crane reports that is not `<repository>@sha256:<64 hex>`
/// fails the Step (exit 1) and writes no result: the image's from `crane
/// push`, or the index's from `crane index append`.
#[test]
fn the_step_fails_on_a_digest_crane_did_not_report() {
    for digest in ["sha256:abc", "latest", "sha256:\"}x"] {
        let h = Harness::new();
        let l = h.layout("app/build[arch=native]", AMD64);
        let ran = h.ran(&[
            ("SCARAB_PUSH_LAYOUTS", &l.line()),
            ("CRANE_PUSH_DIGEST", digest),
        ]);
        assert_eq!(ran.code, Some(1), "one image, {digest}: {}", ran.stderr);
        assert_eq!(ran.calls.len(), 1, "{digest}: {:?}", ran.calls);
        assert!(h.result().is_none(), "{digest}");

        let h = Harness::new();
        let (one, two) = h.two();
        let ran = h.ran(&[
            ("SCARAB_PUSH_LAYOUTS", &lines(&[&one, &two])),
            ("CRANE_DIGEST", digest),
        ]);
        assert_eq!(ran.code, Some(1), "an index, {digest}: {}", ran.stderr);
        assert!(tags(&ran).is_empty(), "{digest}: {:?}", ran.calls);
        assert!(h.result().is_none(), "{digest}");
    }
}

/// A layout as BuildKit may write it, its manifest and config indented one
/// key per line (Go's `MarshalIndent`) and its layer a blob of its own, is
/// read like a compact one: each blob is checked, the image is pushed by
/// digest and tagged, and crane is asked to push an `index.json` naming the
/// indented manifest by its digest and size.
#[test]
fn an_indented_layout_is_pushed_like_a_compact_one() {
    let h = Harness::new();
    let config = serde_json::to_string_pretty(&serde_json::json!({
        "architecture": "arm64",
        "os": "linux",
        "config": { "Labels": { "maintainer": "scarab" } },
        "rootfs": { "type": "layers", "diff_ids": [] },
    }))
    .unwrap();
    let l = h.layout_layers(
        "app/build[arch=native]",
        &config,
        &[&[0u8; 1024]],
        &indented_manifest,
    );
    let manifest = std::fs::read_to_string(l.blob(&l.digest)).unwrap();
    assert!(manifest.contains("\n    \"digest\": "), "{manifest}");
    let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &l.line())]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(
        ran.calls,
        [
            format!("push {} {REPO}@{}", l.oci.display(), l.digest),
            format!("tag {REPO}@{} 1", l.digest),
        ]
    );
    assert_eq!(h.saw(), rewritten_index(&l.digest, l.size));
}

/// BuildKit's key order: a config whose top-level `os` comes after nested
/// Labels and a history entry holding an escaped quote and a `{` is read
/// as the top-level `os`, and joined under an index.
#[test]
fn a_config_with_nested_labels_and_escaped_history_is_read_at_its_top_level() {
    let h = Harness::new();
    let config = r#"{"architecture":"arm64","config":{"Labels":{"maintainer":"x","org.example":"{}"}},"history":[{"created_by":"/bin/sh -c echo \"{\" \"[\""}],"os":"linux","rootfs":{"type":"layers","diff_ids":[]}}"#;
    let one = h.layout("app/build[arch=linux/amd64]", AMD64);
    let l = h.layout_with("app/build[arch=linux/arm64]", config, &manifest_naming);
    let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &lines(&[&one, &l]))]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(
        ran.stdout
            .contains(&format!("scarab: {} is linux/arm64", l.oci.display())),
        "{}",
        ran.stdout
    );
}

/// One way a layout is not what a build wrote; it gets the layout and
/// returns the `layouts` line to give for it, when not its own.
type Break = Box<dyn Fn(&Harness, &Layout) -> Option<String>>;

/// Rows of [`every_layout_check_runs_before_the_first_registry_write`]
/// that only an index refuses: one image's platform is not read, and it
/// gets no arch tag. [`one_image_pushes_a_config_whose_platform_cannot_be_read`]
/// shows one image pushes such configs.
const INDEX_ONLY: [&str; 8] = [
    "the config names no os or architecture",
    "the config spells a key with a \\u escape",
    "a Label names the variant",
    "os and architecture only in Labels",
    "the config starts with a byte-order mark",
    "the architecture is not one this step tags",
    "arm64 with variant v9",
    "amd64 with variant v8",
];

// Attack: a Step before this one, or a Dockerfile RUN, changes a layout after
// its build wrote it: symlinks at any level (to the credential mount, which
// crane would upload as a blob), a FIFO, a directory find cannot read, a
// missing or rewritten index.json, a manifest or config that does not hash
// to its name or is not the one `layouts` names, an index where an image
// should be, or a config crane would read differently than grep does. Safe
// outcome: exit 2 with no crane call at all (with two layouts, not even for
// the first, valid one), no result, and the workspace left as it was. Each
// row runs with the broken layout alone and as the second of two.
#[test]
fn every_layout_check_runs_before_the_first_registry_write() {
    use std::os::unix::fs::symlink;

    const STEP: &str = "app/build[arch=linux/arm64]";
    fn elsewhere(h: &Harness) -> PathBuf {
        let out = h.base.join("elsewhere");
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out).unwrap();
        out
    }
    let rows: Vec<(&str, Break)> = vec![
        (
            ".scarab-build is a symlink",
            Box::new(|h: &Harness, _: &Layout| {
                let out = elsewhere(h);
                std::fs::rename(h.ws().join(".scarab-build"), out.join(".scarab-build")).unwrap();
                symlink(out.join(".scarab-build"), h.ws().join(".scarab-build")).unwrap();
                None
            }),
        ),
        (
            ".scarab-build/<key> is a symlink",
            Box::new(|h: &Harness, l: &Layout| {
                let keyed = l.oci.parent().unwrap();
                let out = elsewhere(h);
                std::fs::rename(keyed, out.join("k")).unwrap();
                symlink(out.join("k"), keyed).unwrap();
                None
            }),
        ),
        (
            ".scarab-build/<key>/oci is a symlink",
            Box::new(|h: &Harness, l: &Layout| {
                let out = elsewhere(h);
                std::fs::rename(&l.oci, out.join("oci")).unwrap();
                symlink(out.join("oci"), &l.oci).unwrap();
                None
            }),
        ),
        (
            "a blob is a symlink to the credential",
            Box::new(|h: &Harness, l: &Layout| {
                symlink(
                    h.base.join("registry/config.json"),
                    l.oci.join("blobs/sha256").join("cd".repeat(32)),
                )
                .unwrap();
                None
            }),
        ),
        (
            "a FIFO in the layout",
            Box::new(|_: &Harness, l: &Layout| {
                let ok = std::process::Command::new("mkfifo")
                    .arg(l.oci.join("blobs/sha256").join("ef".repeat(32)))
                    .status()
                    .unwrap()
                    .success();
                assert!(ok, "mkfifo");
                None
            }),
        ),
        // A failing find is a refusal, not an empty list. (Run as root,
        // find reads the directory and reports the symlink: refused too.)
        (
            "a directory find cannot read, hiding a symlink",
            Box::new(|h: &Harness, l: &Layout| {
                let hidden = l.oci.join("ingest");
                std::fs::create_dir(&hidden).unwrap();
                symlink(h.base.join("registry/config.json"), hidden.join("x")).unwrap();
                std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).unwrap();
                None
            }),
        ),
        (
            "no oci-layout",
            Box::new(|_: &Harness, l: &Layout| {
                std::fs::remove_file(l.oci.join("oci-layout")).unwrap();
                None
            }),
        ),
        (
            "no index.json",
            Box::new(|_: &Harness, l: &Layout| {
                std::fs::remove_file(l.oci.join("index.json")).unwrap();
                None
            }),
        ),
        (
            "index.json holds a backslash",
            Box::new(|_: &Harness, l: &Layout| {
                let index = buildkit_index(&l.digest, l.size)
                    .replace("2026", &format!("20{}", esc("0032")));
                std::fs::write(l.oci.join("index.json"), index).unwrap();
                None
            }),
        ),
        (
            "index.json holds a byte that is not ASCII",
            Box::new(|_: &Harness, l: &Layout| {
                let index = buildkit_index(&l.digest, l.size).replace("2026", "2026\u{e9}");
                std::fs::write(l.oci.join("index.json"), index).unwrap();
                None
            }),
        ),
        (
            "index.json names two manifests",
            Box::new(|_: &Harness, l: &Layout| {
                let other = put(&l.oci, b"[]");
                let index = format!(
                    r#"{{"schemaVersion":2,"manifests":[{{"digest":"{}","size":{}}},{{"digest":"{other}","size":2}}]}}"#,
                    l.digest, l.size
                );
                std::fs::write(l.oci.join("index.json"), index).unwrap();
                None
            }),
        ),
        (
            "index.json names no manifest",
            Box::new(|_: &Harness, l: &Layout| {
                std::fs::write(
                    l.oci.join("index.json"),
                    r#"{"schemaVersion":2,"manifests":[]}"#,
                )
                .unwrap();
                None
            }),
        ),
        (
            "index.json names another manifest whose blob hashes right",
            Box::new(|_: &Harness, l: &Layout| {
                let other = put(&l.oci, b"[]");
                std::fs::write(l.oci.join("index.json"), buildkit_index(&other, 2)).unwrap();
                None
            }),
        ),
        (
            "the manifest does not hash to its name",
            Box::new(|_: &Harness, l: &Layout| {
                let text = std::fs::read_to_string(l.blob(&l.digest)).unwrap();
                std::fs::write(
                    l.blob(&l.digest),
                    text.replace("\"layers\":[]", "\"layers\":[ ]"),
                )
                .unwrap();
                None
            }),
        ),
        (
            "layouts names another digest",
            Box::new(|_: &Harness, l: &Layout| {
                Some(format!(
                    "{} sha256:{}",
                    l.oci.display(),
                    scarab_storage::sha256_hex(b"another image")
                ))
            }),
        ),
        (
            "the manifest is an index",
            Box::new(|_: &Harness, l: &Layout| {
                let index = r#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[]}"#;
                let d = put(&l.oci, index.as_bytes());
                std::fs::write(l.oci.join("index.json"), buildkit_index(&d, index.len())).unwrap();
                Some(format!("{} {d}", l.oci.display()))
            }),
        ),
        (
            "the manifest names two configs",
            Box::new(|_: &Harness, l: &Layout| {
                let m = std::fs::read_to_string(l.blob(&l.digest)).unwrap();
                let m = m.replace("\"layers\":[]", "\"Config\":{},\"layers\":[]");
                let d = put(&l.oci, m.as_bytes());
                std::fs::write(l.oci.join("index.json"), buildkit_index(&d, m.len())).unwrap();
                Some(format!("{} {d}", l.oci.display()))
            }),
        ),
        (
            "the manifest's config holds braces",
            Box::new(|_: &Harness, l: &Layout| {
                let m = std::fs::read_to_string(l.blob(&l.digest)).unwrap();
                let m = m.replace(
                    "\"mediaType\":\"application/vnd.oci.image.config.v1+json\",",
                    "\"mediaType\":\"application/vnd.oci.image.config.v1+json\",\"annotations\":{\"a\":\"b\"},",
                );
                let d = put(&l.oci, m.as_bytes());
                std::fs::write(l.oci.join("index.json"), buildkit_index(&d, m.len())).unwrap();
                Some(format!("{} {d}", l.oci.display()))
            }),
        ),
        (
            "the config blob is missing",
            Box::new(|_: &Harness, l: &Layout| {
                let config = scarab_storage::sha256_hex(config(ARM64).as_bytes());
                std::fs::remove_file(l.blob(&config)).unwrap();
                None
            }),
        ),
        (
            "the config does not hash to its name",
            Box::new(|_: &Harness, l: &Layout| {
                let config = scarab_storage::sha256_hex(config(ARM64).as_bytes());
                std::fs::write(l.blob(&config), crate::config(AMD64)).unwrap();
                None
            }),
        ),
        (
            "the config names no os or architecture",
            Box::new(|h: &Harness, _: &Layout| {
                let l = h.layout_with(STEP, r#"{"rootfs":{}}"#, &manifest_naming);
                Some(l.line())
            }),
        ),
        (
            "the config spells a key with a \\u escape",
            Box::new(|h: &Harness, _: &Layout| {
                let l = h.layout_with(
                    STEP,
                    &format!(
                        r#"{{"architecture":"arm64","o{}":"linux","rootfs":{{}}}}"#,
                        esc("0073")
                    ),
                    &manifest_naming,
                );
                Some(l.line())
            }),
        ),
        // crane reads os, architecture and variant from the config's top
        // level only; a Label of the same name must not decide the
        // platform or the arch tag.
        (
            "a Label names the variant",
            Box::new(|h: &Harness, _: &Layout| {
                let l = h.layout_with(
                    STEP,
                    r#"{"architecture":"arm","os":"linux","config":{"Labels":{"variant":"v7"}},"rootfs":{}}"#,
                    &manifest_naming,
                );
                Some(l.line())
            }),
        ),
        (
            "os and architecture only in Labels",
            Box::new(|h: &Harness, _: &Layout| {
                let l = h.layout_with(
                    STEP,
                    r#"{"config":{"Labels":{"os":"linux","architecture":"arm64"}},"rootfs":{}}"#,
                    &manifest_naming,
                );
                Some(l.line())
            }),
        ),
        (
            "the manifest's only config is nested",
            Box::new(|h: &Harness, _: &Layout| {
                let l = h.layout_with(STEP, &config(ARM64), &|c: &str, n: usize| {
                    format!(
                        r#"{{"schemaVersion":2,"x":{{"config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{c}","size":{n}}}}},"layers":[]}}"#
                    )
                });
                Some(l.line())
            }),
        ),
        // Every failure crane could hit while it pushes is found first.
        (
            "the config starts with a byte-order mark",
            Box::new(|h: &Harness, _: &Layout| {
                let l = h.layout_with(
                    STEP,
                    &format!("\u{feff}{}", config(ARM64)),
                    &manifest_naming,
                );
                Some(l.line())
            }),
        ),
        (
            "a layer blob is missing",
            Box::new(|h: &Harness, _: &Layout| {
                let layer = format!("sha256:{}", scarab_storage::sha256_hex(b"layer"));
                let l = h.layout_with(STEP, &config(ARM64), &|c: &str, n: usize| {
                    manifest_with_layers(c, n, &[(layer.clone(), 5)])
                });
                Some(l.line())
            }),
        ),
        (
            "a layer blob does not hash to its name",
            Box::new(|h: &Harness, _: &Layout| {
                let l = h.layout_layers(STEP, &config(ARM64), &[b"layer"], &manifest_with_layers);
                let layer = format!("sha256:{}", scarab_storage::sha256_hex(b"layer"));
                std::fs::write(l.blob(&layer), b"other").unwrap();
                Some(l.line())
            }),
        ),
        (
            "a layer digest is sha512",
            Box::new(|h: &Harness, _: &Layout| {
                let l = h.layout_with(STEP, &config(ARM64), &|c: &str, n: usize| {
                    manifest_with_layers(c, n, &[(format!("sha512:{}", "a".repeat(128)), 5)])
                });
                Some(l.line())
            }),
        ),
        (
            "a layer digest walks out of the blobs directory",
            Box::new(|h: &Harness, _: &Layout| {
                let l = h.layout_with(STEP, &config(ARM64), &|c: &str, n: usize| {
                    manifest_with_layers(c, n, &[("sha256:../../etc/passwd".to_string(), 5)])
                });
                Some(l.line())
            }),
        ),
        // A referrer (an attestation or signature) is not an image.
        (
            "the manifest names a subject",
            Box::new(|h: &Harness, _: &Layout| {
                let subject = format!("sha256:{}", scarab_storage::sha256_hex(b"{}"));
                let l = h.layout_with(STEP, &config(ARM64), &|c: &str, n: usize| {
                    manifest_naming(c, n).replace(
                        r#","layers":[]"#,
                        &format!(
                            r#","layers":[],"subject":{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"{subject}","size":2}}"#
                        ),
                    )
                });
                put(&l.oci, b"{}");
                Some(l.line())
            }),
        ),
        // An image in an index gets an arch tag; an architecture or
        // variant outside the known ones is refused there. One image gets
        // no arch tag, so these rows run with two layouts only.
        (
            "the architecture is not one this step tags",
            Box::new(|h: &Harness, _: &Layout| {
                let l = h.layout(STEP, r#""architecture":"0-rc1","os":"linux""#);
                Some(l.line())
            }),
        ),
        (
            "arm64 with variant v9",
            Box::new(|h: &Harness, _: &Layout| {
                let l = h.layout(
                    STEP,
                    r#""architecture":"arm64","os":"linux","variant":"v9""#,
                );
                Some(l.line())
            }),
        ),
        (
            "amd64 with variant v8",
            Box::new(|h: &Harness, _: &Layout| {
                let l = h.layout(
                    STEP,
                    r#""architecture":"amd64","os":"linux","variant":"v8""#,
                );
                Some(l.line())
            }),
        ),
    ];
    for (what, broken) in &rows {
        for count in [1, 2] {
            if count == 1 && INDEX_ONLY.contains(what) {
                continue;
            }
            let h = Harness::new();
            let (one, two) = h.two();
            if count == 1 {
                std::fs::remove_dir_all(one.oci.parent().unwrap()).unwrap();
            }
            let first = std::fs::read(one.oci.join("index.json")).ok();
            let line = broken(&h, &two).unwrap_or_else(|| two.line());
            let layouts = if count == 1 {
                line
            } else {
                format!("{}\n{line}\n", one.line())
            };
            let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &layouts)]);
            let _ = std::fs::set_permissions(
                two.oci.join("ingest"),
                std::fs::Permissions::from_mode(0o755),
            );
            assert_eq!(ran.code, Some(2), "{what} ({count}): {}", ran.stderr);
            assert!(
                ran.calls.is_empty(),
                "{what} ({count}): crane ran: {:?}",
                ran.calls
            );
            assert!(h.result().is_none(), "{what} ({count})");
            assert!(
                h.build_dir_kept(),
                "{what} ({count}): the workspace is left as it was"
            );
            assert!(
                ran.stderr.contains("scarab: push refused: "),
                "{what} ({count}): {}",
                ran.stderr
            );
            if count == 2 {
                assert_eq!(
                    std::fs::read(one.oci.join("index.json")).ok(),
                    first,
                    "{what}: the first layout's index.json is rewritten only to push"
                );
            }
        }
    }
    // The controls: the same setups, unbroken, push.
    let h = Harness::new();
    let (one, two) = h.two();
    let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &lines(&[&one, &two]))]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    let h = Harness::new();
    let (one, two) = h.two();
    std::fs::remove_dir_all(one.oci.parent().unwrap()).unwrap();
    let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &two.line())]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
}

/// In an index, a Label named `os.version` must not make a platform,
/// whether or not the image gets an arch tag; nor may an architecture this
/// Step does not know join an index, with `arch_tags: false` too.
#[test]
fn top_level_and_known_architecture_checks_hold_without_arch_tags() {
    let h = Harness::new();
    let one = h.layout("app/build[arch=linux/amd64]", AMD64);
    let l = h.layout_with(
        "app/build[arch=linux/arm64]",
        r#"{"architecture":"arm64","os":"linux","config":{"Labels":{"os.version":"10.0.1"}},"rootfs":{}}"#,
        &manifest_naming,
    );
    let ran = h.ran(&[
        ("SCARAB_PUSH_LAYOUTS", &lines(&[&one, &l])),
        ("SCARAB_PUSH_ARCH_TAGS", "false"),
    ]);
    assert_eq!(ran.code, Some(2), "{}", ran.stderr);
    assert!(
        ran.stderr.contains("somewhere other than its top level"),
        "{}",
        ran.stderr
    );
    assert!(ran.calls.is_empty(), "crane ran: {:?}", ran.calls);

    let h = Harness::new();
    let one = h.layout("app/build[arch=linux/amd64]", AMD64);
    let odd = h.layout(
        "app/build[arch=linux/arm64]",
        r#""architecture":"0-rc1","os":"linux""#,
    );
    let ran = h.ran(&[
        ("SCARAB_PUSH_LAYOUTS", &lines(&[&one, &odd])),
        ("SCARAB_PUSH_ARCH_TAGS", "false"),
    ]);
    assert_eq!(ran.code, Some(2), "{}", ran.stderr);
    assert!(
        ran.stderr
            .contains("an architecture or variant this step does not tag"),
        "{}",
        ran.stderr
    );
    assert!(ran.calls.is_empty(), "crane ran: {:?}", ran.calls);
}

// Attack: a `layouts` line (rendered from a build's result, which a process
// a Dockerfile RUN left behind can rewrite) names a path that passes a loose
// prefix check but is not a build's layout: outside the build directory,
// up and back into it, up out of it, one level deeper, a key of the wrong
// length or case, a space, a path that does not end in the layout, a
// trailing '/', another root's build directory. Safe outcome: exit 2 before
// crane runs, though a valid layout exists for the build.
#[test]
fn a_layout_path_outside_the_build_directory_is_refused() {
    let h = Harness::new();
    let l = h.layout("app/build[arch=native]", AMD64);
    let root = h.ws().display().to_string();
    let k = key("app/build[arch=native]");
    let d = &l.digest;
    std::fs::create_dir_all(h.ws().join(".scarab-build/a")).unwrap();
    for path in [
        format!("{root}/x/{k}/oci"),
        format!("{root}/.scarab-build/../.scarab-build/{k}/oci"),
        format!("{root}/.scarab-build/../{k}/oci"),
        format!("{root}/.scarab-build/a/{k}/oci"),
        format!("{root}/.scarab-build/{}/oci", &k[..31]),
        format!("{root}/.scarab-build/{k}0/oci"),
        format!("{root}/.scarab-build/{}/oci", k.to_uppercase()),
        format!("{root}/.scarab-build/{k} /oci"),
        format!("{root}/.scarab-build/{k}/oci/blobs"),
        format!("{root}/.scarab-build/{k}/oci/"),
        format!("{root}/.scarab-build/{k}"),
        format!("/etc/.scarab-build/{k}/oci"),
        format!("/etc/x/{k}/oci"),
    ] {
        let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &format!("{path} {d}"))]);
        assert_eq!(ran.code, Some(2), "{path}: {}", ran.stderr);
        assert!(ran.calls.is_empty(), "{path}: crane ran: {:?}", ran.calls);
    }
    // The same layout by its own path pushes.
    let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &l.line())]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
}

// Attack: `.scarab-build` is a real directory, but the key's directory is
// a symlink to a valid layout elsewhere in the workspace (another Step's
// output), so the path stays inside the workspace and is still not the
// build's. Safe outcome: exit 2 before crane runs.
#[test]
fn a_layout_resolving_elsewhere_is_refused() {
    let h = Harness::new();
    let l = h.layout("app/build[arch=native]", AMD64);
    let keyed = l.oci.parent().unwrap().to_path_buf();
    std::fs::rename(&keyed, h.ws().join("other")).unwrap();
    std::os::unix::fs::symlink("../other", &keyed).unwrap();
    let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &l.line())]);
    assert_eq!(ran.code, Some(2), "{}", ran.stderr);
    assert!(ran.calls.is_empty(), "crane ran: {:?}", ran.calls);
}

/// `layouts` is one `<path> sha256:<64 lower-case hex>` per line. Anything
/// else (a missing or doubled space, an empty path or digest, a digest of
/// another form, an empty line among layouts, more than one at the end, a
/// path twice, the placeholder the library renders for a build with no
/// layout) exits 2 before crane runs, so a build that published no layout
/// is not left out unnoticed.
#[test]
fn malformed_layouts_lines_are_refused() {
    let h = Harness::new();
    let (one, two) = h.two();
    let (p, d) = (one.oci.display().to_string(), one.digest.clone());
    let hex = d.trim_start_matches("sha256:");
    let (l1, l2) = (one.line(), two.line());
    for layouts in [
        format!("{p}{d}"),
        format!("{p}  {d}"),
        format!("{p} "),
        format!(" {d}"),
        p.clone(),
        format!("{p} sha256:{}", hex.to_uppercase()),
        format!("{p} sha256:{}", &hex[..63]),
        format!("{p} sha512:{hex}"),
        format!("{p} {hex}"),
        format!("{l1}\n\n{l2}"),
        format!("\n{l1}"),
        format!("{l1}\n{l2}\n\n"),
        format!("{l1}\n{l1}"),
        "(native wrote no layout)".to_string(),
        format!("{l1}\n(linux/arm64 wrote no layout)"),
    ] {
        let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &layouts)]);
        assert_eq!(ran.code, Some(2), "{layouts:?}: {}", ran.stderr);
        assert!(
            ran.calls.is_empty(),
            "{layouts:?}: crane ran: {:?}",
            ran.calls
        );
    }
    // One line break at the end is the form a `|` block renders.
    let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &format!("{l1}\n{l2}\n"))]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
}

// Attack: two layouts of one platform (two builds placed on one
// architecture's nodes): the index would hold two entries a client picks
// between by order. Safe outcome: exit 2 before any registry write.
#[test]
fn two_layouts_of_one_platform_are_refused_before_any_write() {
    let h = Harness::new();
    let one = h.layout("app/build[arch=linux/amd64]", AMD64);
    let two = h.layout("app/build[arch=linux/arm64]", AMD64);
    let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &lines(&[&one, &two]))]);
    assert_eq!(ran.code, Some(2), "{}", ran.stderr);
    assert!(
        ran.stderr.contains("an index holds one image per platform"),
        "{}",
        ran.stderr
    );
    assert!(ran.calls.is_empty(), "crane ran: {:?}", ran.calls);
    assert!(h.build_dir_kept());

    // arm64 and arm64/v8 are one platform, as containerd reads them.
    let h = Harness::new();
    let v8 = h.layout("app/build[arch=linux/amd64]", ARM64);
    let plain = h.layout(
        "app/build[arch=linux/arm64]",
        r#""architecture":"arm64","os":"linux""#,
    );
    let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &lines(&[&v8, &plain]))]);
    assert_eq!(ran.code, Some(2), "{}", ran.stderr);
    assert!(ran.calls.is_empty(), "crane ran: {:?}", ran.calls);
}

/// The tags the Step would write are all checked first: an arch tag over
/// 128 characters, an extra tag that is an arch tag too, or one that is not
/// a tag name, exits 2 before crane runs. Variants keep two arm images'
/// arch tags apart.
#[test]
fn arch_and_extra_tags_over_128_or_colliding_are_refused() {
    let image = |n: usize| format!("registry.example/app:{}", "t".repeat(n));
    let (fits, over) = (image(122), image(123));
    for (what, target, extra, code) in [
        ("an arch tag of 128 characters", fits.as_str(), "", 0),
        ("an arch tag of 129 characters", over.as_str(), "", 2),
        (
            "an extra tag that is an arch tag",
            "registry.example/app:1",
            "1-amd64",
            2,
        ),
        (
            "an extra tag of 129 characters",
            "registry.example/app:1",
            &"e".repeat(129) as &str,
            2,
        ),
        (
            "an extra tag starting '.'",
            "registry.example/app:1",
            ".latest",
            2,
        ),
        (
            "an extra tag starting '-'",
            "registry.example/app:1",
            "-latest",
            2,
        ),
        (
            "an extra tag holding '/'",
            "registry.example/app:1",
            "a/b",
            2,
        ),
        (
            "an extra tag holding ':'",
            "registry.example/app:1",
            "a:b",
            2,
        ),
        (
            "an extra tag holding '@'",
            "registry.example/app:1",
            "a@b",
            2,
        ),
    ] {
        let h = Harness::new();
        let (one, two) = h.two();
        let ran = h.ran(&[
            ("SCARAB_PUSH_LAYOUTS", &lines(&[&one, &two])),
            ("SCARAB_PUSH_IMAGE", target),
            ("SCARAB_PUSH_EXTRA_TAGS", extra),
        ]);
        assert_eq!(ran.code, Some(code), "{what}: {}", ran.stderr);
        if code == 2 {
            assert!(ran.calls.is_empty(), "{what}: crane ran: {:?}", ran.calls);
        } else {
            let tag = format!("{}-amd64", "t".repeat(122));
            assert_eq!(tag.len(), 128);
            assert!(
                ran.calls
                    .iter()
                    .any(|c| c == &format!("tag {REPO}@{} {tag}", one.digest)),
                "{what}: {:?}",
                ran.calls
            );
        }
    }

    // An extra tag's rules hold for one image too.
    let h = Harness::new();
    let l = h.layout("app/build[arch=native]", AMD64);
    let ran = h.ran(&[
        ("SCARAB_PUSH_LAYOUTS", &l.line()),
        ("SCARAB_PUSH_EXTRA_TAGS", "a:b"),
    ]);
    assert_eq!((ran.code, ran.calls.len()), (Some(2), 0), "{}", ran.stderr);

    // amd64/v1 is amd64: its arch tag has no variant.
    let h = Harness::new();
    let v1 = h.layout(
        "app/build[arch=linux/amd64]",
        r#""architecture":"amd64","os":"linux","variant":"v1""#,
    );
    let arm = h.layout("app/build[arch=linux/arm64]", ARM64);
    let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &lines(&[&v1, &arm]))]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert!(
        ran.calls
            .contains(&format!("tag {REPO}@{} 1-amd64", v1.digest)),
        "{:?}",
        ran.calls
    );

    // 32-bit arm keeps its variant.
    let h = Harness::new();
    let v6 = h.layout("app/build[arch=linux/arm/v6]", ARM_V6);
    let v7 = h.layout("app/build[arch=linux/arm/v7]", ARM_V7);
    let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &lines(&[&v6, &v7]))]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(
        tags(&ran),
        [
            format!("tag {REPO}@{} 1-arm-v6", v6.digest),
            format!("tag {REPO}@{} 1-arm-v7", v7.digest),
        ]
    );
}

/// An extra tag named twice, or the same as the target's own tag, is
/// written once: for one image, `crane tag` writes the target's tag and
/// each extra tag once on the image's digest; for an index, `index append`
/// writes the target's tag and each extra tag goes once on the index.
#[test]
fn extra_tags_are_written_once() {
    let h = Harness::new();
    let l = h.layout("app/build[arch=native]", AMD64);
    let ran = h.ran(&[
        ("SCARAB_PUSH_LAYOUTS", &l.line()),
        ("SCARAB_PUSH_EXTRA_TAGS", "1 latest\nlatest"),
    ]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(
        tags(&ran),
        [
            format!("tag {REPO}@{} 1", l.digest),
            format!("tag {REPO}@{} latest", l.digest),
        ]
    );

    let h = Harness::new();
    let (one, two) = h.two();
    let ran = h.ran(&[
        ("SCARAB_PUSH_LAYOUTS", &lines(&[&one, &two])),
        ("SCARAB_PUSH_EXTRA_TAGS", "1 latest\nlatest"),
        ("SCARAB_PUSH_ARCH_TAGS", "false"),
    ]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(tags(&ran), [format!("tag {REPO}@{PUSHED} latest")]);
}

/// A fork pull request's Run (SCARAB_FORK_PR `true`, empty, or unset) exits
/// 0 before it reads any input: garbage in `layouts`, no target and a bad
/// `push` are not refused, nothing is pushed, and the workspace is not
/// touched.
#[test]
fn a_fork_reads_no_input() {
    let h = Harness::new();
    let l = h.layout("app/build[arch=native]", AMD64);
    for fork in ["true", "", UNSET] {
        let ran = h.ran(&[
            ("SCARAB_FORK_PR", fork),
            ("SCARAB_PUSH", "maybe"),
            ("SCARAB_PUSH_LAYOUTS", "../../etc oops"),
            ("SCARAB_PUSH_IMAGE", ""),
            ("SCARAB_PUSH_ARCH_TAGS", "maybe"),
        ]);
        assert_eq!(ran.code, Some(0), "{fork:?}: {}", ran.stderr);
        assert!(
            ran.stdout.starts_with("scarab: not pushed"),
            "{fork:?}: {}",
            ran.stdout
        );
        assert!(ran.calls.is_empty(), "{fork:?}: crane ran: {:?}", ran.calls);
        assert!(h.result().is_none());
        assert!(l.oci.join("index.json").is_file(), "{fork:?}");
    }
}

/// crane must report the digest the layout holds; another one fails the
/// Step (exit 1) before any tag or index is written, with no result.
#[test]
fn a_crane_push_reporting_another_digest_fails_the_step() {
    let h = Harness::new();
    let l = h.layout("app/build[arch=native]", AMD64);
    let ran = h.ran(&[
        ("SCARAB_PUSH_LAYOUTS", &l.line()),
        ("CRANE_PUSH_DIGEST", PUSHED),
    ]);
    assert_eq!(ran.code, Some(1), "{}", ran.stderr);
    assert_eq!(
        ran.calls,
        [format!("push {} {REPO}@{}", l.oci.display(), l.digest)]
    );
    assert!(h.result().is_none());
}

/// `arch_tags: false` writes no arch tag: the layouts are pushed by digest
/// and joined, and nothing else.
#[test]
fn arch_tags_false_writes_no_arch_tag() {
    let h = Harness::new();
    let (one, two) = h.two();
    let ran = h.ran(&[
        ("SCARAB_PUSH_LAYOUTS", &lines(&[&one, &two])),
        ("SCARAB_PUSH_ARCH_TAGS", "false"),
    ]);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    let (d1, d2) = (&one.digest, &two.digest);
    assert_eq!(
        ran.calls,
        [
            format!("push {} {REPO}@{d1}", one.oci.display()),
            format!("push {} {REPO}@{d2}", two.oci.display()),
            format!("index append -m {REPO}@{d1} -m {REPO}@{d2} -t {REPO}:1"),
        ]
    );
}

// Attack: a build result whose `layout` holds a line break (written in the
// build Pod, where a Dockerfile RUN's process can reach it) adds a line to
// `layouts`, and so an image of its choosing to the index, or turns one
// image into an index. Safe outcome: SCARAB_PUSH_LAYOUT_COUNT (the library
// sets it to the number of build Steps) must be set; any other count of
// layouts, a count that is not a number, and an unset or empty count each
// exit 2 before crane runs.
#[test]
fn a_layout_count_other_than_the_one_expected_is_refused() {
    let h = Harness::new();
    let one = h.layout("app/build[arch=linux/amd64]", AMD64);
    let two = h.layout("app/build[arch=linux/arm64]", ARM64);
    let three = h.layout("app/build[arch=linux/arm/v7]", ARM_V7);
    let (l1, l2, l3) = (one.line(), two.line(), three.line());
    for (count, layouts, code) in [
        ("2", format!("{l1}\n{l2}\n{l3}"), 2),
        ("2", l1.clone(), 2),
        ("1", format!("{l1}\n{l2}"), 2),
        ("2", "\n".to_string(), 2),
        ("two", format!("{l1}\n{l2}"), 2),
        ("-1", format!("{l1}\n{l2}"), 2),
        // The library always sets it: unset or empty is refused.
        ("", l1.clone(), 2),
        (UNSET, l1.clone(), 2),
        (UNSET, format!("{l1}\n{l2}\n{l3}"), 2),
        ("1", l1.clone(), 0),
        ("3", format!("{l1}\n{l2}\n{l3}"), 0),
        ("2", format!("{l1}\n{l2}"), 0),
        // Compared as text: "02" is not 2.
        ("02", format!("{l1}\n{l2}"), 2),
    ] {
        // Each accepted run removes the layouts; put them back.
        let _ = h.layout("app/build[arch=linux/amd64]", AMD64);
        let _ = h.layout("app/build[arch=linux/arm64]", ARM64);
        let _ = h.layout("app/build[arch=linux/arm/v7]", ARM_V7);
        let ran = h.ran(&[
            ("SCARAB_PUSH_LAYOUT_COUNT", count),
            ("SCARAB_PUSH_LAYOUTS", &layouts),
        ]);
        assert_eq!(
            ran.code,
            Some(code),
            "{count:?} {layouts:?}: {}",
            ran.stderr
        );
        if code == 2 {
            assert!(
                ran.calls.is_empty(),
                "{count:?} {layouts:?}: crane ran: {:?}",
                ran.calls
            );
        }
    }
}

/// #219: a layout line carries a digest only a build's result supplies:
/// with no results directory (Scarab not collecting results) a push is
/// refused before any registry call, naming the setting that turns results
/// on, whatever `layouts` holds.
#[test]
fn layouts_without_results_are_refused() {
    let h = Harness::new();
    let l = h.layout("app/build[arch=native]", AMD64);
    std::fs::remove_dir(h.base.join("results")).unwrap();
    for layouts in [l.line(), String::new()] {
        let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", &layouts)]);
        assert_eq!(ran.code, Some(2), "{layouts:?}: {}", ran.stderr);
        assert_eq!(
            ran.stderr.trim_end(),
            "scarab: push refused: results are not collected, so the layouts' digests cannot be \
             checked against the builds'; set the server's results token secret \
             (SCARAB_RESULTS_TOKEN_SECRET, the chart value secrets.resultsTokenSecret)"
        );
        assert!(ran.calls.is_empty(), "crane ran: {:?}", ran.calls);
        assert!(h.build_dir_kept());
    }
}

/// `push: false` and a fork's Run exit 0 before the results check: they
/// push nothing, so nothing needs checking.
#[test]
fn push_false_and_fork_exit_before_the_results_check() {
    let h = Harness::new();
    let l = h.layout("app/build[arch=native]", AMD64);
    std::fs::remove_dir(h.base.join("results")).unwrap();
    let line = l.line();
    for given in [
        ("SCARAB_PUSH", "false"),
        ("SCARAB_FORK_PR", "true"),
        ("SCARAB_FORK_PR", ""),
    ] {
        let ran = h.ran(&[("SCARAB_PUSH_LAYOUTS", line.as_str()), given]);
        assert_eq!(ran.code, Some(0), "{given:?}: {}", ran.stderr);
        assert!(
            ran.calls.is_empty(),
            "{given:?}: crane ran: {:?}",
            ran.calls
        );
        assert!(h.build_dir_kept(), "{given:?}");
    }
}
