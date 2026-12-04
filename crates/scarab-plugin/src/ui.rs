//! What a Plugin shows in the web UI: its PluginUiContributions.
//!
//! Scarab never draws a vendor's UI. A Plugin that holds `contribute_ui`
//! names the places ([`UiExtensionPoint`]) where the Run page loads one of
//! its own pages in a sandboxed frame with an opaque origin
//! ([`PluginUiTrustTier::Framed`]): the page runs script, but it cannot act
//! as the viewer, read Scarab, or navigate the page around it. Core serves
//! the page from the Plugin's own HTTP server, under `/ui/`, on the port an
//! endpoint uses ([`crate::PLUGIN_ENDPOINT_PORT`]).
//!
//! A contribution does not make the Plugin `trusted_service`: a framed page
//! sees only the context core hands it for the one Run a viewer looks at.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
    InstallationState, PluginCapability, PluginError, PluginInstallation, ReadRequestRefusal,
};

/// The most UI contributions one manifest may declare.
pub const MAX_UI_CONTRIBUTIONS: usize = 8;
/// The longest `entry`, in characters.
pub const MAX_UI_ENTRY_CHARS: usize = 128;
/// The path every UI request is forwarded under, on the Plugin's own server.
/// No endpoint may register it: both are served on one port.
pub const UI_PATH_PREFIX: &str = "ui";
/// The first segment of every frame data call's path, under [`UI_PATH_PREFIX`]
/// (`/ui/api/...`). A static file is never under it.
pub const UI_DATA_SEGMENT: &str = "api";

/// A place on the Run page where a Plugin's frame may show. The set is
/// closed and grows only with a Scarab release; a manifest naming another
/// place is refused when it is parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiExtensionPoint {
    /// Below the pane of a gate step this installation releases.
    StepPanel,
    /// Below the step graph of a Run with at least one such gate.
    RunPanel,
}

impl UiExtensionPoint {
    /// Every point, in declaration order.
    pub const ALL: [UiExtensionPoint; 2] =
        [UiExtensionPoint::StepPanel, UiExtensionPoint::RunPanel];

    /// The wire name (`step_panel`, `run_panel`).
    pub fn as_str(self) -> &'static str {
        match self {
            UiExtensionPoint::StepPanel => "step_panel",
            UiExtensionPoint::RunPanel => "run_panel",
        }
    }

    /// The point with wire name `s`.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == s)
    }

    /// The heights, in CSS pixels, a frame at this point may have: the
    /// manifest's initial `height`, and every height the frame asks for
    /// later, are held to it.
    pub fn height_range(self) -> std::ops::RangeInclusive<u16> {
        match self {
            UiExtensionPoint::StepPanel => 80..=1200,
            UiExtensionPoint::RunPanel => 48..=480,
        }
    }
}

/// How a contribution is shown. Only the sandboxed frame exists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginUiTrustTier {
    /// A sandboxed iframe with an opaque origin: script runs, nothing else
    /// of Scarab's is reachable from it.
    #[default]
    Framed,
}

impl PluginUiTrustTier {
    /// The wire name (`framed`).
    pub fn as_str(self) -> &'static str {
        match self {
            PluginUiTrustTier::Framed => "framed",
        }
    }
}

/// One PluginUiContribution: a page of the Plugin shown at a point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginUiContribution {
    pub point: UiExtensionPoint,
    #[serde(default)]
    pub tier: PluginUiTrustTier,
    /// The page the frame opens, relative to the Plugin's `/ui/`:
    /// `step.html`, `pages/run.html`.
    pub entry: String,
    /// The frame's initial height in CSS pixels, within the point's
    /// [`UiExtensionPoint::height_range`].
    pub height: u16,
}

impl PluginUiContribution {
    /// One line an admin reads on the approval screen.
    pub fn describe(&self) -> String {
        format!(
            "{}: {} ({}, {} px)",
            self.point.as_str(),
            self.entry,
            self.tier.as_str(),
            self.height
        )
    }

    fn validate(&self) -> Result<(), PluginError> {
        let invalid = |m: String| Err(PluginError::InvalidManifest(m));
        let point = self.point.as_str();
        if !is_ui_entry(&self.entry) {
            return invalid(format!(
                "ui `{point}`: entry `{}` must be a relative path of 1-{MAX_UI_ENTRY_CHARS} \
                 characters, segments of `a-z`, `0-9`, `.`, `_`, `-` (no `..`), ending in `.html`",
                self.entry.escape_debug()
            ));
        }
        if self
            .entry
            .split('/')
            .next()
            .is_some_and(reads_as_data_segment)
        {
            return invalid(format!(
                "ui `{point}`: entry `{}` is under `{UI_DATA_SEGMENT}/`, where a frame's data \
                 calls go, not its pages",
                self.entry
            ));
        }
        let range = self.point.height_range();
        if !range.contains(&self.height) {
            return invalid(format!(
                "ui `{point}`: height {} is outside {}-{}",
                self.height,
                range.start(),
                range.end()
            ));
        }
        Ok(())
    }
}

/// Check a manifest's `ui` list: at most [`MAX_UI_CONTRIBUTIONS`], one per
/// point, each valid.
pub(crate) fn validate_contributions(ui: &[PluginUiContribution]) -> Result<(), PluginError> {
    if ui.len() > MAX_UI_CONTRIBUTIONS {
        return Err(PluginError::InvalidManifest(format!(
            "at most {MAX_UI_CONTRIBUTIONS} ui contributions, got {}",
            ui.len()
        )));
    }
    let mut points = BTreeSet::new();
    for contribution in ui {
        contribution.validate()?;
        if !points.insert(contribution.point) {
            return Err(PluginError::InvalidManifest(format!(
                "ui `{}` is listed twice",
                contribution.point.as_str()
            )));
        }
    }
    Ok(())
}

/// Is `entry` a page path the frame may open: relative, segments of
/// `[a-z0-9._-]`, none empty, `.` or `..`, ending in `.html`?
fn is_ui_entry(entry: &str) -> bool {
    !entry.is_empty()
        && entry.chars().count() <= MAX_UI_ENTRY_CHARS
        && entry.ends_with(".html")
        && entry.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && segment.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
                })
        })
}

/// Why an installation shows no page at a point now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiPageUnavailable {
    /// It has no page there: no `contribute_ui`, or no `ui` entry for the
    /// point.
    NoPage,
    /// Killed by an admin.
    Killed,
    /// Held by the plugin runtime.
    Held,
}

impl PluginInstallation {
    /// The page this installation shows at `point`, if it may show one now:
    /// it holds `contribute_ui` with a `ui` entry there, is enabled, and is
    /// not held by the plugin runtime.
    pub fn ui_page(
        &self,
        point: UiExtensionPoint,
    ) -> Result<&PluginUiContribution, UiPageUnavailable> {
        let page = self
            .manifest
            .capabilities
            .contains(&PluginCapability::ContributeUi)
            .then(|| self.manifest.ui_at(point))
            .flatten()
            .ok_or(UiPageUnavailable::NoPage)?;
        if self.state != InstallationState::Enabled {
            return Err(UiPageUnavailable::Killed);
        }
        if self.held_by_the_runtime() {
            return Err(UiPageUnavailable::Held);
        }
        Ok(page)
    }
}

/// A frame request's path under an installation's frame path, read one
/// way only ([`read_ui_path`]). Each is canonical, starts with `/`, and is
/// forwarded under `/ui` on the Plugin's server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiPath {
    /// A static file: no credential, no context.
    File(String),
    /// A data call: `/api` or under `/api/`.
    Data(String),
}

/// Read `raw_path` (still percent-encoded, with its leading `/`) as a frame
/// request's path: refused unless it reads one way only (the broker's path
/// rules), and refused when its first segment reads as [`UI_DATA_SEGMENT`]
/// without being exactly that (`Api`, `api.`, `api%20`, `api;v=1`): such a
/// path would go out as a static file with no credential, and a plugin
/// server that routes without case, trims dots or spaces, or strips `;`
/// parameters would take it for a data call.
pub fn read_ui_path(raw_path: &str) -> Result<UiPath, ReadRequestRefusal> {
    let path = crate::connection::canonical_forward_path(raw_path)?;
    let first = path
        .trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or_default();
    if first == UI_DATA_SEGMENT {
        Ok(UiPath::Data(path))
    } else if reads_as_data_segment(first) {
        Err(ReadRequestRefusal::MalformedPath(format!(
            "a data call's path starts with `{UI_DATA_SEGMENT}/`, exactly"
        )))
    } else {
        Ok(UiPath::File(path))
    }
}

/// Could a plugin's server read path segment `segment` as [`UI_DATA_SEGMENT`]:
/// before any `;` parameter, do its ASCII alphanumerics, lowercased, spell
/// `api`? `segment` is canonical (as `canonical_forward_path` writes it): a
/// percent-encoded byte is never alphanumeric there, so `%XX` is skipped.
fn reads_as_data_segment(segment: &str) -> bool {
    let head = segment.split(';').next().unwrap_or_default();
    let mut spelled = String::new();
    let mut bytes = head.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            bytes.next();
            bytes.next();
        } else if b.is_ascii_alphanumeric() {
            spelled.push(b.to_ascii_lowercase() as char);
        }
    }
    spelled == UI_DATA_SEGMENT
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contribution(point: UiExtensionPoint, entry: &str, height: u16) -> PluginUiContribution {
        PluginUiContribution {
            point,
            tier: PluginUiTrustTier::Framed,
            entry: entry.into(),
            height,
        }
    }

    #[test]
    fn an_entry_is_a_relative_html_path_of_plain_segments() {
        for ok in ["step.html", "pages/run.html", "a-b_c.d.html"] {
            assert!(is_ui_entry(ok), "{ok}");
        }
        let long = format!("{}.html", "a".repeat(MAX_UI_ENTRY_CHARS));
        for bad in [
            "",
            "/step.html",
            "../step.html",
            "a/../step.html",
            "./step.html",
            "a//step.html",
            "step.js",
            "Step.html",
            "st ep.html",
            "step.html?x",
            "step%2f.html",
            "étape.html",
            long.as_str(),
        ] {
            assert!(!is_ui_entry(bad), "{bad}");
        }
    }

    #[test]
    fn a_segment_that_reads_as_api_is_named_by_its_letters() {
        for near in [
            "api", "API", "Api", "api.", "api-", "_api", "api%20", "a%2Epi", "api;x",
        ] {
            assert!(reads_as_data_segment(near), "{near}");
        }
        for other in ["apis", "api.html", "a", "rapid", "api2", "%61pi"] {
            assert!(!reads_as_data_segment(other), "{other}");
        }
    }

    #[test]
    fn a_frame_path_is_a_file_a_data_call_or_refused() {
        assert_eq!(
            read_ui_path("/api/data"),
            Ok(UiPath::Data("/api/data".into()))
        );
        assert_eq!(read_ui_path("/api"), Ok(UiPath::Data("/api".into())));
        assert_eq!(read_ui_path("/%61pi/x"), Ok(UiPath::Data("/api/x".into())));
        assert_eq!(read_ui_path("/apis/x"), Ok(UiPath::File("/apis/x".into())));
        assert_eq!(
            read_ui_path("/step.html"),
            Ok(UiPath::File("/step.html".into()))
        );
        for near in [
            "/Api/data",
            "/API",
            "/api;x/data",
            "/aPi;v=1",
            "/api%20/data",
            "/api./data",
            "/_api/data",
            "/a/%2e%2e/x",
        ] {
            assert!(read_ui_path(near).is_err(), "{near}");
        }
    }

    #[test]
    fn no_page_is_under_the_data_segment() {
        for bad in ["api/step.html", "api./step.html", "api-/x.html"] {
            assert!(
                validate_contributions(&[contribution(UiExtensionPoint::StepPanel, bad, 300)])
                    .is_err(),
                "{bad}"
            );
        }
        for ok in ["api.html", "apis/step.html", "pages/api/step.html"] {
            assert!(
                validate_contributions(&[contribution(UiExtensionPoint::StepPanel, ok, 300)])
                    .is_ok(),
                "{ok}"
            );
        }
    }

    #[test]
    fn heights_are_held_to_their_point() {
        use UiExtensionPoint::*;
        for (point, height, ok) in [
            (StepPanel, 80, true),
            (StepPanel, 1200, true),
            (StepPanel, 79, false),
            (StepPanel, 1201, false),
            (RunPanel, 48, true),
            (RunPanel, 480, true),
            (RunPanel, 47, false),
            (RunPanel, 481, false),
        ] {
            assert_eq!(
                validate_contributions(&[contribution(point, "p.html", height)]).is_ok(),
                ok,
                "{point:?} {height}"
            );
        }
    }

    #[test]
    fn one_contribution_per_point_and_a_closed_vocabulary() {
        let twice = [
            contribution(UiExtensionPoint::StepPanel, "a.html", 300),
            contribution(UiExtensionPoint::StepPanel, "b.html", 300),
        ];
        assert!(validate_contributions(&twice).is_err());
        let unknown: Result<PluginUiContribution, _> = serde_json::from_value(
            serde_json::json!({ "point": "org_tab", "entry": "a.html", "height": 300 }),
        );
        assert!(unknown.is_err());
        let unknown_tier: Result<PluginUiContribution, _> = serde_json::from_value(
            serde_json::json!({ "point": "step_panel", "tier": "trusted_dom", "entry": "a.html", "height": 300 }),
        );
        assert!(unknown_tier.is_err());
        let defaulted: PluginUiContribution = serde_json::from_value(
            serde_json::json!({ "point": "step_panel", "entry": "a.html", "height": 300 }),
        )
        .unwrap();
        assert_eq!(defaulted.tier, PluginUiTrustTier::Framed);
    }
}
