//! Servo-facing UIAI lifecycle primitives.
//!
//! The safe UIAI core owns document-mode decisions, origin/path policy rules,
//! hydration stability and validated snapshot serialization. Constellation is
//! the sole intended owner of SitePolicyCache. Disk mapping is deliberately
//! left to the isolated embedding/FFI boundary so this crate remains safe.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::{
    ClassStateMap, ConversionReport, HybridScene, ResolvedDocument, SceneGraphView, SgbinError,
};

/// Site-policy entries expire after seven days.
pub const SITE_POLICY_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Hydration snapshots are written only after this much structural quiet time.
pub const POST_HYDRATION_STABILITY: Duration = Duration::from_millis(150);

/// The policy cached for one origin and path prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SitePolicy {
    /// Prefer the general UIAI runtime for this path after a fast-path deopt.
    PreferUiAiGeneral,
    /// Keep HTML documents on Servo's traditional Web pipeline.
    PreferServoNative,
}

/// A cache key is origin-scoped and path-prefix scoped. Path prefixes match at
/// a segment boundary: /app does not match /apple.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SitePolicyKey {
    /// Serialized origin, including scheme and authority.
    pub origin: String,
    /// Path prefix to which the policy applies.
    pub path_prefix: String,
}

impl SitePolicyKey {
    /// Construct a normalized policy key.
    pub fn new(origin: impl Into<String>, path_prefix: impl Into<String>) -> Self {
        let path = path_prefix.into();
        let path_prefix = if path.is_empty() {
            "/".to_owned()
        } else if path.starts_with('/') {
            path
        } else {
            format!("/{path}")
        };
        Self {
            origin: origin.into(),
            path_prefix,
        }
    }

    fn matches_path(&self, path: &str) -> bool {
        if self.path_prefix == "/" {
            return path.starts_with('/');
        }
        path == self.path_prefix
            || path
                .strip_prefix(&self.path_prefix)
                .is_some_and(|suffix| suffix.starts_with('/'))
    }
}

#[derive(Clone, Copy, Debug)]
struct SitePolicyEntry {
    policy: SitePolicy,
    expires_at: Instant,
}

/// Expiring origin/path policy cache. Constellation is its single owner;
/// Script, Net and Paint must not keep independent policy caches.
#[derive(Debug)]
pub struct SitePolicyCache {
    ttl: Duration,
    entries: HashMap<SitePolicyKey, SitePolicyEntry>,
}

impl Default for SitePolicyCache {
    fn default() -> Self {
        Self::new(SITE_POLICY_TTL)
    }
}

impl SitePolicyCache {
    /// Create a cache with an explicit TTL. Tests can use short durations.
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: HashMap::new(),
        }
    }

    /// Insert or refresh one policy.
    pub fn insert(&mut self, key: SitePolicyKey, policy: SitePolicy, now: Instant) {
        self.entries.insert(
            key,
            SitePolicyEntry {
                policy,
                expires_at: now + self.ttl,
            },
        );
    }

    /// Look up the most specific unexpired path-prefix policy.
    pub fn get(&mut self, origin: &str, path: &str, now: Instant) -> Option<SitePolicy> {
        self.entries.retain(|_, entry| entry.expires_at > now);
        self.entries
            .iter()
            .filter(|(key, _)| key.origin == origin && key.matches_path(path))
            .max_by_key(|(key, _)| key.path_prefix.len())
            .map(|(_, entry)| entry.policy)
    }

    /// Remove expired entries and return the number of retained entries.
    pub fn prune(&mut self, now: Instant) -> usize {
        self.entries.retain(|_, entry| entry.expires_at > now);
        self.entries.len()
    }

    /// Number of live entries after expiration is applied.
    pub fn len(&mut self, now: Instant) -> usize {
        self.prune(now)
    }

    /// Whether there are no live entries.
    pub fn is_empty(&mut self, now: Instant) -> bool {
        self.len(now) == 0
    }

    /// Configured time-to-live.
    pub fn ttl(&self) -> Duration {
        self.ttl
    }
}

/// Classify a network Content-Type after removing parameters and surrounding whitespace.
/// MIME matching is ASCII case-insensitive, as required by the media type grammar.
pub fn classify_content_type(content_type: &str) -> DocumentRepresentation {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        "application/vnd.uiai+sgbin" | "text/uiai" => {
            DocumentRepresentation::ExplicitSgbin
        },
        "text/html" => DocumentRepresentation::Html,
        _ => DocumentRepresentation::Other,
    }
}

/// A document's explicitly declared representation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DocumentRepresentation {
    /// application/vnd.uiai+sgbin or text/uiai.
    ExplicitSgbin,
    /// text/html with an explicit UIAI opt-in supplied by the embedder.
    Html,
    /// Any other representation.
    Other,
}

/// Inputs used to select the per-document mode. HTML conversion requires both
/// the preference and explicit embedder consent; a global preference alone
/// never changes ordinary Web document semantics.
#[derive(Clone, Copy, Debug)]
pub struct PipelineSelectionInput {
    /// The MIME/representation selected by network or embedder.
    pub representation: DocumentRepresentation,
    /// The registered uiai_engine_enabled preference.
    pub engine_enabled: bool,
    /// Explicit per-document HTML conversion opt-in from the embedder.
    pub explicit_html_opt_in: bool,
    /// Whether SGBIN validation completed successfully.
    pub sgbin_validated: bool,
    /// Whether the conversion report requires UIAI general mode.
    pub conversion_requires_deopt: bool,
    /// Whether a semantic-equivalent general UIAI runtime is available.
    pub ui_ai_general_available: bool,
    /// Whether a verifiable Web alternative was explicitly supplied.
    pub explicit_web_fallback_available: bool,
}

/// The state of one document's UIAI routing machine.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UiAiMode {
    /// No UIAI processing is selected; keep normal Servo HTML/CSS.
    ServoNative,
    /// A declared SGBIN document is being validated.
    Probing,
    /// Use the validated native SGBIN pipeline.
    SgbinFastPath,
    /// Leave the O(N) subset but preserve UIAI semantics.
    UiAiGeneral { reason: String },
    /// Use Servo's Web pipeline only because an explicit Web alternative exists.
    ServoNativeFallback { reason: String },
    /// No semantically valid execution path is available.
    Failed { reason: String },
}

/// Per-document mode selection and deoptimization state machine.
#[derive(Clone, Debug)]
pub struct UiAiModeStateMachine {
    mode: UiAiMode,
}

impl Default for UiAiModeStateMachine {
    fn default() -> Self {
        Self {
            mode: UiAiMode::ServoNative,
        }
    }
}

impl UiAiModeStateMachine {
    /// Current mode.
    pub fn mode(&self) -> &UiAiMode {
        &self.mode
    }

    /// Select a mode from explicit representation, embedder consent and site policy.
    /// Ordinary HTML remains Servo-native by default.
    pub fn select(
        &mut self,
        input: PipelineSelectionInput,
        site_policy: Option<SitePolicy>,
        conversion_report: Option<&ConversionReport>,
    ) -> UiAiMode {
        let report_requires_deopt =
            conversion_report.is_some_and(ConversionReport::requires_deopt);
        let requires_deopt = input.conversion_requires_deopt || report_requires_deopt;

        self.mode = match input.representation {
            DocumentRepresentation::Other => UiAiMode::ServoNative,
            DocumentRepresentation::ExplicitSgbin => {
                if input.sgbin_validated {
                    UiAiMode::SgbinFastPath
                } else {
                    UiAiMode::Failed {
                        reason: "Declared SGBIN document failed validation".to_owned(),
                    }
                }
            },
            DocumentRepresentation::Html => {
                if !input.engine_enabled || !input.explicit_html_opt_in {
                    UiAiMode::ServoNative
                } else if site_policy == Some(SitePolicy::PreferServoNative) {
                    UiAiMode::ServoNative
                } else if site_policy == Some(SitePolicy::PreferUiAiGeneral) {
                    self.deopt_mode(
                        "cached site policy prefers UIAI general mode".to_owned(),
                        input.ui_ai_general_available,
                        input.explicit_web_fallback_available,
                    )
                } else if requires_deopt {
                    self.deopt_mode(
                        "HTML conversion is outside the proven fast subset".to_owned(),
                        input.ui_ai_general_available,
                        input.explicit_web_fallback_available,
                    )
                } else if input.sgbin_validated {
                    UiAiMode::SgbinFastPath
                } else {
                    UiAiMode::Failed {
                        reason: "Converted HTML did not produce validated SGBIN".to_owned(),
                    }
                }
            },
        };
        self.mode.clone()
    }

    /// Process a runtime deopt request. UIAI general mode is preferred; Web
    /// fallback is legal only when a verified alternative was explicitly supplied.
    pub fn request_deopt(
        &mut self,
        reason: impl Into<String>,
        ui_ai_general_available: bool,
        explicit_web_fallback_available: bool,
    ) -> UiAiMode {
        self.mode = self.deopt_mode(
            reason.into(),
            ui_ai_general_available,
            explicit_web_fallback_available,
        );
        self.mode.clone()
    }

    fn deopt_mode(
        &self,
        reason: String,
        ui_ai_general_available: bool,
        explicit_web_fallback_available: bool,
    ) -> UiAiMode {
        if ui_ai_general_available {
            UiAiMode::UiAiGeneral { reason }
        } else if explicit_web_fallback_available {
            UiAiMode::ServoNativeFallback { reason }
        } else {
            UiAiMode::Failed { reason }
        }
    }
}

/// A stable key for one post-hydration SGBIN snapshot.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SnapshotKey {
    /// Storage partition (private-browsing/container/origin partition).
    pub partition_key: String,
    /// URL pathname, without query or fragment.
    pub pathname: String,
}

impl SnapshotKey {
    /// Construct a snapshot key.
    pub fn new(partition_key: impl Into<String>, pathname: impl Into<String>) -> Self {
        Self {
            partition_key: partition_key.into(),
            pathname: pathname.into(),
        }
    }

    fn file_stem(&self) -> String {
        let mut digest = Sha256::new();
        digest.update((self.partition_key.len() as u64).to_le_bytes());
        digest.update(self.partition_key.as_bytes());
        digest.update((self.pathname.len() as u64).to_le_bytes());
        digest.update(self.pathname.as_bytes());
        let hash = digest.finalize();
        let mut output = String::with_capacity(hash.len() * 2 + 5);
        for byte in hash {
            use std::fmt::Write as _;
            let _ = write!(output, "{byte:02x}");
        }
        output.push_str(".sgbn");
        output
    }
}

/// A partitioned on-disk snapshot cache. The caller must pass the partition key
/// from Servo's existing storage partitioning and validate every loaded file.
#[derive(Clone, Debug)]
pub struct HydratedSnapshotCache {
    root: PathBuf,
}

impl HydratedSnapshotCache {
    /// Create the cache directory if needed.
    pub fn new(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    /// Store one clean validated SGBIN file with an atomic rename.
    pub fn store(&self, key: &SnapshotKey, bytes: &[u8]) -> Result<PathBuf, SnapshotError> {
        SceneGraphView::parse_zero_copy(bytes).map_err(SnapshotError::InvalidSgbin)?;
        let destination = self.root.join(key.file_stem());
        static NEXT_TEMP: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let temp = self.root.join(format!(
            ".{}.{}.{}.tmp",
            key.file_stem(),
            std::process::id(),
            NEXT_TEMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));

        let result = (|| -> io::Result<()> {
            let mut file = OpenOptions::new().write(true).create_new(true).open(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::rename(&temp, &destination)?;
            File::open(&self.root)?.sync_all()?;
            Ok(())
        })();

        if let Err(error) = result {
            let _ = fs::remove_file(&temp);
            return Err(SnapshotError::Io(error));
        }
        Ok(destination)
    }

    /// Read and validate a cached snapshot. The isolated Servo script/FFI
    /// boundary can instead use snapshot_path() and open a read-only mmap.
    pub fn load_bytes(&self, key: &SnapshotKey) -> Result<Option<Vec<u8>>, SnapshotError> {
        let path = self.root.join(key.file_stem());
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(SnapshotError::Io(error)),
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(SnapshotError::Io)?;
        SceneGraphView::parse_zero_copy(&bytes).map_err(SnapshotError::InvalidSgbin)?;
        Ok(Some(bytes))
    }

    /// Resolve the file path for a caller that owns a memory-mapping boundary.
    pub fn snapshot_path(&self, key: &SnapshotKey) -> PathBuf {
        self.root.join(key.file_stem())
    }

    /// Remove one entry from the current storage partition/path.
    pub fn remove(&self, key: &SnapshotKey) -> Result<(), SnapshotError> {
        match fs::remove_file(self.snapshot_path(key)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(SnapshotError::Io(error)),
        }
    }

    /// The directory used for this cache.
    pub fn root(&self) -> &Path {
        &self.root
    }
}

/// Tracks structural stability after hydration/bootstrap mutations.
#[derive(Clone, Copy, Debug)]
pub struct HydrationStability {
    stable_since: Instant,
}

impl HydrationStability {
    /// Start a stability window at now.
    pub fn new(now: Instant) -> Self {
        Self { stable_since: now }
    }

    /// Reset the stability window after a structural mutation.
    pub fn mark_structural_mutation(&mut self, now: Instant) {
        self.stable_since = now;
    }

    /// Whether the structure has been quiet for at least 150 ms.
    pub fn is_stable(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.stable_since) >= POST_HYDRATION_STABILITY
    }
}

/// Snapshot failures are surfaced; no stale cache entry is treated as valid.
#[derive(Debug)]
pub enum SnapshotError {
    /// Filesystem operation failed.
    Io(io::Error),
    /// The generated/loaded SGBIN failed validation.
    InvalidSgbin(SgbinError),
    /// The effective scene could not be flattened.
    InvalidScene,
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for SnapshotError {}

/// Write a post-hydration snapshot only after 150 ms of structural stability.
pub fn snapshot_hydrated_scene(
    scene: &HybridScene<'_>,
    signal_values: &[f32],
    class_state_map: &ClassStateMap,
    stability: &HydrationStability,
    cache: &HydratedSnapshotCache,
    key: &SnapshotKey,
    now: Instant,
) -> Result<Option<PathBuf>, SnapshotError> {
    if !stability.is_stable(now) {
        return Ok(None);
    }
    let document = scene
        .snapshot_document(signal_values, class_state_map)
        .map_err(|_| SnapshotError::InvalidScene)?;
    let bytes = document.write_sgbin().map_err(SnapshotError::InvalidSgbin)?;
    cache.store(key, &bytes).map(Some)
}

#[cfg(test)]
mod tests {
    use super::{
        DocumentRepresentation, HydratedSnapshotCache, HydrationStability, PipelineSelectionInput,
        SitePolicy, SitePolicyCache, SitePolicyKey, SnapshotKey, UiAiMode, UiAiModeStateMachine,
        POST_HYDRATION_STABILITY, SITE_POLICY_TTL, snapshot_hydrated_scene,
    };
    use crate::{
        ClassStateBinding, Constraints, HybridScene, NodeKind, Property, PropertyValue,
        ResolvedDocument, SceneGraphView, SceneNode, Signal,
    };
    use std::fs;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    #[test]
    fn site_policy_cache_uses_longest_prefix_and_seven_day_ttl() {
        let now = Instant::now();
        let mut cache = SitePolicyCache::default();
        assert_eq!(cache.ttl(), SITE_POLICY_TTL);
        cache.insert(
            SitePolicyKey::new("https://example.test", "/"),
            SitePolicy::PreferUiAiGeneral,
            now,
        );
        cache.insert(
            SitePolicyKey::new("https://example.test", "/app"),
            SitePolicy::PreferServoNative,
            now,
        );
        assert_eq!(
            cache.get("https://example.test", "/app/home", now),
            Some(SitePolicy::PreferServoNative)
        );
        assert_eq!(
            cache.get("https://example.test", "/apple", now),
            Some(SitePolicy::PreferUiAiGeneral)
        );
        assert_eq!(
            cache.get("https://example.test", "/app", now + SITE_POLICY_TTL),
            None
        );
    }

    #[test]
    fn state_machine_requires_explicit_html_opt_in_and_explicit_web_alternative() {
        let mut machine = UiAiModeStateMachine::default();
        let ordinary_html = PipelineSelectionInput {
            representation: DocumentRepresentation::Html,
            engine_enabled: true,
            explicit_html_opt_in: false,
            sgbin_validated: true,
            conversion_requires_deopt: false,
            ui_ai_general_available: false,
            explicit_web_fallback_available: false,
        };
        assert_eq!(machine.select(ordinary_html, None, None), UiAiMode::ServoNative);
        assert_eq!(
            machine.request_deopt("unsupported layout", false, false),
            UiAiMode::Failed {
                reason: "unsupported layout".to_owned()
            }
        );
        assert_eq!(
            machine.request_deopt("explicit Web alternative", false, true),
            UiAiMode::ServoNativeFallback {
                reason: "explicit Web alternative".to_owned()
            }
        );
    }

    #[test]
    fn cached_ui_ai_general_policy_is_applied_to_opted_in_html() {
        let mut machine = UiAiModeStateMachine::default();
        let input = PipelineSelectionInput {
            representation: DocumentRepresentation::Html,
            engine_enabled: true,
            explicit_html_opt_in: true,
            sgbin_validated: true,
            conversion_requires_deopt: false,
            ui_ai_general_available: true,
            explicit_web_fallback_available: false,
        };

        assert_eq!(
            machine.select(input, Some(SitePolicy::PreferUiAiGeneral), None),
            UiAiMode::UiAiGeneral {
                reason: "cached site policy prefers UIAI general mode".to_owned(),
            }
        );
    }

    #[test]
    fn mime_classifier_recognizes_only_the_two_explicit_uiai_types() {
        assert_eq!(
            super::classify_content_type("application/vnd.uiai+sgbin"),
            DocumentRepresentation::ExplicitSgbin
        );
        assert_eq!(
            super::classify_content_type(" TEXT/UIAI ; charset=binary"),
            DocumentRepresentation::ExplicitSgbin
        );
        assert_eq!(
            super::classify_content_type("text/html; charset=utf-8"),
            DocumentRepresentation::Html
        );
        assert_eq!(
            super::classify_content_type("application/xhtml+xml"),
            DocumentRepresentation::Other
        );
    }

    #[test]
    fn explicit_sgbin_mime_selects_fast_path_or_a_stable_error() {
        let mut machine = UiAiModeStateMachine::default();
        let mut input = PipelineSelectionInput {
            representation: DocumentRepresentation::ExplicitSgbin,
            engine_enabled: false,
            explicit_html_opt_in: false,
            sgbin_validated: true,
            conversion_requires_deopt: false,
            ui_ai_general_available: false,
            explicit_web_fallback_available: false,
        };
        assert_eq!(machine.select(input, None, None), UiAiMode::SgbinFastPath);
        input.sgbin_validated = false;
        assert!(matches!(
            machine.select(input, None, None),
            UiAiMode::Failed { .. }
        ));
    }

    #[test]
    fn snapshot_hydrated_scene_waits_for_stability_then_writes_sgbin() {
        let mut document = ResolvedDocument::new();
        let mut node = SceneNode::new(2, NodeKind::Box);
        node.set_property(Property::new("width", PropertyValue::LengthU(120.0)));
        node.set_property(Property::new("height", PropertyValue::LengthU(40.0)));
        node.set_property(Property::new("text", PropertyValue::String("hydrated".into())));
        document.nodes[0].children.push(1);
        document.nodes.push(node);
        document.signals.push(Signal::constant(1.0));
        document.class_state_map.insert(ClassStateBinding {
            stable_node_id: 2,
            class_name: "ready".into(),
            signal_index: 0,
            enabled: true,
        });
        let bytes = document.write_sgbin().expect("SGBIN");
        let view = SceneGraphView::parse_owned(bytes).expect("validated SGBIN");
        let mut scene = HybridScene::new(view);
        scene
            .set_property(2, Property::new("text", PropertyValue::String("post-hydration".into())))
            .expect("patch");

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("uiai-snapshot-test-{unique}"));
        let cache = HydratedSnapshotCache::new(&root).expect("cache directory");
        let key = SnapshotKey::new("partition-A", "/app");
        let now = Instant::now();
        let stability = HydrationStability::new(now);
        assert!(
            snapshot_hydrated_scene(
                &scene,
                &[1.0],
                &document.class_state_map,
                &stability,
                &cache,
                &key,
                now + Duration::from_millis(149),
            )
            .expect("not stable")
            .is_none()
        );
        let path = snapshot_hydrated_scene(
            &scene,
            &[1.0],
            &document.class_state_map,
            &stability,
            &cache,
            &key,
            now + POST_HYDRATION_STABILITY,
        )
        .expect("snapshot")
        .expect("stable snapshot");
        assert!(path.exists());
        let bytes = cache.load_bytes(&key).expect("load").expect("cache hit");
        let view = SceneGraphView::parse_zero_copy(&bytes).expect("validated cache snapshot");
        assert_eq!(
            view.property_str(1, "text").expect("text property"),
            Some("post-hydration")
        );
        fs::remove_dir_all(root).expect("remove test cache");
    }
}
