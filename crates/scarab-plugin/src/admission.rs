//! Admission: the checks an install or an upgrade passes before an
//! installation is stored (ADR-0072 §10, ADR-0086 §8).
//!
//! The checks run in three stages, and each stage needs what the one before
//! it returned:
//!
//! 1. [`PluginImage::parse`], before the manifest is read: the image is
//!    pinned by digest (or, under the dev knob, by tag).
//! 2. [`AdmittedManifest::admit`], on the manifest as read: every rule of
//!    the manifest holds and it asks only for capabilities this release
//!    runs.
//! 3. [`AdmittedManifest::admit_to_run`], once the caller has confirmed the
//!    manifest is the one reviewed: the manifest names the image's
//!    repository, a `trusted_service` plugin runs from a listed publisher,
//!    and the config has declared keys only.
//!
//! The caller's own steps (reading the manifest, comparing its hash with the
//! reviewed one) sit between the stages.

use std::collections::BTreeMap;
use std::ops::Deref;

use crate::{
    admit_for_mmp, image_repository, is_image_repository, trusted_publisher, PluginError,
    PluginManifest,
};

/// An image reference whose form was checked: `<repository>@sha256:<64
/// lowercase hex>`, or `<repository>:<tag>` when a tag was allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginImage<'a>(&'a str);

impl<'a> PluginImage<'a> {
    /// `image` if it is `<repository>@sha256:<64 lowercase hex>`, for any
    /// repository: a digest is what an admin approves (ADR-0072 §10), and a
    /// tag can change under the same name. `<repository>:<tag>` only when
    /// `allow_tag` (the dev knob), for every plugin alike. `None` for
    /// anything else.
    pub fn parse(image: &'a str, allow_tag: bool) -> Option<Self> {
        if let Some((repository, digest)) = image.split_once("@sha256:") {
            if is_image_repository(repository)
                && digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Some(Self(image));
            }
        } else if allow_tag {
            // The tag is after the last `:` of the last path component, so a
            // registry port is not read as one.
            let last = image.rsplit('/').next().unwrap_or(image);
            if let Some((_, tag)) = last.rsplit_once(':') {
                let repository = &image[..image.len() - tag.len() - 1];
                let ok = !tag.is_empty()
                    && tag.len() <= 128
                    && !tag.starts_with(['.', '-'])
                    && tag
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
                if ok && is_image_repository(repository) {
                    return Some(Self(image));
                }
            }
        }
        None
    }

    /// The reference as given.
    pub fn as_str(self) -> &'a str {
        self.0
    }
}

/// The image an admitted manifest would run with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageToRun<'a> {
    /// The image the request names. The manifest must name its repository,
    /// when it names one.
    Requested(PluginImage<'a>),
    /// The installation's image, kept by an upgrade that names no new one.
    /// It was checked against the manifest it was installed with, and is not
    /// checked against the new one.
    Installed(&'a str),
}

/// Why an image may not run as a `trusted_service` plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustRefusal {
    /// The image is named by tag and tags are not allowed.
    NotPinned,
    /// The operator does not list the image's repository.
    PublisherNotListed { repository: String },
}

/// Why [`AdmittedManifest::admit_to_run`] refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionRefusal {
    /// The manifest names another image repository, or the config has a key
    /// the manifest does not declare or a value out of bounds.
    Rule(PluginError),
    /// The manifest registers an endpoint and the image is not one a
    /// `trusted_service` plugin may run from.
    Trust(TrustRefusal),
}

/// A manifest [`admit_for_mmp`] accepted. The only way to get one is
/// [`AdmittedManifest::admit`], so a manifest that reaches
/// [`admit_to_run`](Self::admit_to_run) has passed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedManifest(PluginManifest);

impl AdmittedManifest {
    /// `manifest`, if every rule of it holds and it asks only for
    /// capabilities this release runs ([`admit_for_mmp`]).
    pub fn admit(manifest: PluginManifest) -> Result<Self, PluginError> {
        admit_for_mmp(&manifest)?;
        Ok(Self(manifest))
    }

    /// May this manifest run with `image`, and with `config` when an
    /// installation is created? Checked in this order:
    ///
    /// 1. a requested image is of the repository the manifest names;
    /// 2. the image may run this manifest as `trusted_service`
    ///    ([`PluginManifest::check_trusted_service`]);
    /// 3. `config`, when given, has declared keys and bounded values only.
    pub fn admit_to_run(
        &self,
        image: ImageToRun<'_>,
        trusted_publishers: &[String],
        allow_tag: bool,
        config: Option<&BTreeMap<String, String>>,
    ) -> Result<(), AdmissionRefusal> {
        let image = match image {
            ImageToRun::Requested(image) => {
                self.0
                    .check_image(image.as_str())
                    .map_err(AdmissionRefusal::Rule)?;
                image.as_str()
            }
            ImageToRun::Installed(image) => image,
        };
        self.0
            .check_trusted_service(image, trusted_publishers, allow_tag)
            .map_err(AdmissionRefusal::Trust)?;
        if let Some(config) = config {
            self.0
                .validate_config(config)
                .map_err(AdmissionRefusal::Rule)?;
        }
        Ok(())
    }

    /// The manifest, to store.
    pub fn into_manifest(self) -> PluginManifest {
        self.0
    }
}

impl Deref for AdmittedManifest {
    type Target = PluginManifest;

    fn deref(&self) -> &PluginManifest {
        &self.0
    }
}

impl PluginManifest {
    /// May `image` run as a `trusted_service` plugin with this manifest
    /// (ADR-0086 §8)? Only a manifest with an endpoint registration is
    /// asked anything: then the image must be pinned by digest (a tag when
    /// `allow_tag`, the dev knob) and its repository must be one of
    /// `trusted_publishers`, the operator's list as [`trusted_publisher`]
    /// normalises it. No publisher is trusted by default, Scarab's own
    /// included.
    pub fn check_trusted_service(
        &self,
        image: &str,
        trusted_publishers: &[String],
        allow_tag: bool,
    ) -> Result<(), TrustRefusal> {
        if self.trust_tier().is_none() {
            return Ok(());
        }
        if !image.contains("@sha256:") && !allow_tag {
            return Err(TrustRefusal::NotPinned);
        }
        let repository = image_repository(image);
        let trusted = trusted_publisher(repository)
            .is_some_and(|r| trusted_publishers.iter().any(|t| *t == r));
        if !trusted {
            return Err(TrustRefusal::PublisherNotListed {
                repository: repository.to_string(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parses(image: &str, allow_tag: bool) -> bool {
        PluginImage::parse(image, allow_tag).is_some()
    }

    #[test]
    fn any_repository_is_accepted_by_digest_only() {
        let digest = "a".repeat(64);
        for repo in [
            "ghcr.io/thulasi-ram/scarab-plugin-argocd",
            "ghcr.io/someone-else/slack-notifier",
            "registry.example.com:5000/team/plugin",
            "plugin",
        ] {
            assert!(parses(&format!("{repo}@sha256:{digest}"), false), "{repo}");
            assert!(!parses(&format!("{repo}:v1"), false), "{repo}");
        }
        for image in [
            format!("ghcr.io/x/p@sha256:{}", "A".repeat(64)),
            format!("ghcr.io/x/p@sha256:{}", "a".repeat(63)),
            format!("ghcr.io/x/p@sha512:{digest}"),
            format!("ghcr.io/X/p@sha256:{digest}"),
            format!("@sha256:{digest}"),
            format!("ghcr.io//p@sha256:{digest}"),
            format!("ghcr.io/x/p:v1@sha256:{digest}"),
            "ghcr.io/x/p".to_string(),
        ] {
            assert!(!parses(&image, false), "{image}");
        }
    }

    #[test]
    fn the_dev_knob_admits_a_tag_of_any_repository() {
        assert!(parses("ghcr.io/x/argocd:dev", true));
        assert!(parses("registry:5000/x/p:verify", true));
        assert!(parses("scarab-plugin-argocd:verify", true));
        for image in [
            "ghcr.io/x/p:",
            "ghcr.io/x/p:-x",
            "ghcr.io/x/p",
            "registry:5000/x/p",
        ] {
            assert!(!parses(image, true), "{image}");
        }
    }
}
