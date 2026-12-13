/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![forbid(unsafe_code)]

//! Partitioned, crash-safe disk storage for converted UIAI SGBIN snapshots.
//!
//! The ordinary HTTP cache remains authoritative for Web documents. This cache is
//! used only by callers that have explicitly selected the UIAI conversion path.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::sgbin::{SceneGraphView, SgbinError};
use crate::shared_bridge::{HandleInterner, LegacyIdMap};
use crate::StylesheetIndex;
use crate::{PropertyValue, ResolvedDocument, SceneNode};

const INDEX_VERSION: u32 = 1;
const INDEX_FILE: &str = "index.json";
const PAGE_DIR: &str = "pages";
const SPA_DIR: &str = "spa";
const STYLESHEET_DIR: &str = "stylesheets";
const SUBTREE_DIR: &str = "subtrees";
pub const CONVERTER_VERSION: &str = "uiai-html-css-v0.9.0";
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Input dimensions that distinguish a converted representation from another
/// request sharing the same browser HTTP cache partition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PartitionKeyInput {
    pub converter_version: String,
    pub top_level_site: String,
    pub frame_origin: String,
    pub is_cross_site: bool,
    pub dpr_milli: u32,
    pub color_scheme: String,
    pub vary_digest: [u8; 32],
    /// The caller supplies Servo's already-normalized URL. The fragment must be absent.
    pub normalized_url: String,
}

/// A BLAKE3 digest of every input that can change HTML-to-SGBIN output.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct PartitionedCacheKey(String);

impl PartitionedCacheKey {
    pub fn new(input: &PartitionKeyInput) -> Self {
        let mut hasher = blake3::Hasher::new();
        hash_field(&mut hasher, input.converter_version.as_bytes());
        hash_field(&mut hasher, input.top_level_site.as_bytes());
        hash_field(&mut hasher, input.frame_origin.as_bytes());
        hash_field(&mut hasher, &[u8::from(input.is_cross_site)]);
        hash_field(&mut hasher, &input.dpr_milli.to_le_bytes());
        hash_field(&mut hasher, input.color_scheme.as_bytes());
        hash_field(&mut hasher, &input.vary_digest);
        hash_field(&mut hasher, input.normalized_url.as_bytes());
        Self(hex(&hasher.finalize().as_bytes()[..]))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn from_hex(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        (value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then_some(Self(value.to_ascii_lowercase()))
    }
}

fn hash_field(hasher: &mut blake3::Hasher, value: &[u8]) {
    hasher.update(&(value.len() as u64).to_le_bytes());
    hasher.update(value);
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

pub fn digest_vary_headers(
    vary: Option<&str>,
    request_headers: &BTreeMap<String, String>,
) -> [u8; 32] {
    let mut names: Vec<_> = vary
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty() && *name != "*")
        .map(str::to_ascii_lowercase)
        .collect();
    names.sort();
    names.dedup();

    let mut hasher = blake3::Hasher::new();
    for name in names {
        hash_field(&mut hasher, name.as_bytes());
        let value = request_headers
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(&name))
            .map(|(_, value)| value.as_bytes());
        // HTTP Vary distinguishes an absent field from a present empty value.
        // Encode presence separately so those two request variants cannot alias.
        hasher.update(&[u8::from(value.is_some())]);
        hash_field(&mut hasher, value.unwrap_or_default());
    }
    *hasher.finalize().as_bytes()
}

/// Cache-Control directives used by the UIAI representation cache.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CacheControlDirectives {
    pub no_store: bool,
    pub no_cache: bool,
    pub must_revalidate: bool,
    pub max_age_seconds: Option<u64>,
    pub stale_while_revalidate_seconds: Option<u64>,
    pub vary_star: bool,
}

/// Upper bounds are deliberately independent of server-provided values.
#[derive(Clone, Copy, Debug)]
pub struct TtlPolicy {
    pub default_soft_ttl: Duration,
    pub max_soft_ttl: Duration,
    pub max_stale_while_revalidate: Duration,
    pub max_retention: Duration,
    pub max_disk_bytes: u64,
}

impl Default for TtlPolicy {
    fn default() -> Self {
        Self {
            default_soft_ttl: Duration::from_secs(300),
            max_soft_ttl: Duration::from_secs(24 * 60 * 60),
            max_stale_while_revalidate: Duration::from_secs(24 * 60 * 60),
            max_retention: Duration::from_secs(7 * 24 * 60 * 60),
            max_disk_bytes: 256 * 1024 * 1024,
        }
    }
}

/// The result of applying HTTP directives and the local TTL ceilings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EffectiveTtl {
    pub bypass: bool,
    pub requires_revalidation: bool,
    pub soft_ttl: Duration,
    pub stale_while_revalidate: Duration,
    pub retention: Duration,
}

pub fn parse_cache_control(
    cache_control: Option<&str>,
    vary: Option<&str>,
    policy: TtlPolicy,
) -> (CacheControlDirectives, EffectiveTtl) {
    let mut directives = CacheControlDirectives::default();
    let mut saw_max_age = false;
    let mut invalid_max_age = false;
    let mut saw_swr = false;
    let mut invalid_swr = false;

    for item in split_cache_directives(cache_control.unwrap_or_default()) {
        let (name, value) = item
            .split_once('=')
            .map_or((item.trim(), None), |(name, value)| {
                (name.trim(), Some(value.trim().trim_matches('"')))
            });
        match name.to_ascii_lowercase().as_str() {
            "no-store" => directives.no_store = true,
            "no-cache" => directives.no_cache = true,
            "must-revalidate" | "proxy-revalidate" => directives.must_revalidate = true,
            "max-age" => {
                // Duplicate or malformed freshness values must never fall back to
                // the local default TTL. Treat the response as immediately stale.
                if saw_max_age {
                    invalid_max_age = true;
                }
                saw_max_age = true;
                match parse_delta_seconds(value) {
                    Some(seconds) => directives.max_age_seconds = Some(seconds),
                    None => invalid_max_age = true,
                }
            },
            "stale-while-revalidate" => {
                // An invalid or ambiguous SWR extension disables stale serving,
                // while leaving a valid max-age usable.
                if saw_swr {
                    invalid_swr = true;
                }
                saw_swr = true;
                match parse_delta_seconds(value) {
                    Some(seconds) => directives.stale_while_revalidate_seconds = Some(seconds),
                    None => invalid_swr = true,
                }
            },
            _ => {},
        }
    }
    directives.vary_star = vary
        .unwrap_or_default()
        .split(',')
        .any(|value| value.trim() == "*");

    let bypass = directives.no_store || directives.vary_star;
    let requires_revalidation = directives.no_cache || directives.must_revalidate || invalid_max_age;
    let soft = if directives.no_cache || invalid_max_age {
        Duration::ZERO
    } else {
        Duration::from_secs(
            directives
                .max_age_seconds
                .unwrap_or(policy.default_soft_ttl.as_secs()),
        )
        .min(policy.max_soft_ttl)
        .min(policy.max_retention)
    };
    let stale = if directives.no_cache || directives.must_revalidate || invalid_max_age || invalid_swr {
        Duration::ZERO
    } else {
        Duration::from_secs(directives.stale_while_revalidate_seconds.unwrap_or(0))
            .min(policy.max_stale_while_revalidate)
            .min(policy.max_retention.saturating_sub(soft))
    };
    // Keep stale validators for a bounded retention period even after the
    // SWR window closes; serving and retention lifetimes are distinct.
    let retention = policy.max_retention;
    (
        directives.clone(),
        EffectiveTtl {
            bypass,
            requires_revalidation,
            soft_ttl: soft,
            stale_while_revalidate: stale,
            retention,
        },
    )
}

fn parse_delta_seconds(value: Option<&str>) -> Option<u64> {
    let value = value?;
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn split_cache_directives(value: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut quoted = false;
    let mut start = 0;
    for (index, character) in value.char_indices() {
        match character {
            '"' => quoted = !quoted,
            ',' if !quoted => {
                result.push(value[start..index].trim());
                start = index + 1;
            },
            _ => {},
        }
    }
    if start <= value.len() {
        result.push(value[start..].trim());
    }
    result
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheRecordKind {
    Page,
    SpaSnapshot,
}

#[derive(Clone, Debug, Default)]
pub struct CacheArtifacts {
    pub stylesheets: Vec<Vec<u8>>,
    pub subtrees: Vec<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub struct CacheStoreOptions {
    pub cache_control: Option<String>,
    pub vary: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub kind: CacheRecordKind,
    pub artifacts: CacheArtifacts,
}

impl Default for CacheStoreOptions {
    fn default() -> Self {
        Self {
            cache_control: None,
            vary: None,
            etag: None,
            last_modified: None,
            kind: CacheRecordKind::Page,
            artifacts: CacheArtifacts::default(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CacheStoreResult {
    Stored { checksum: [u8; 32], size_bytes: u64 },
    Bypassed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CacheHit {
    pub key: String,
    pub kind: CacheRecordKind,
    pub path: PathBuf,
    pub checksum: [u8; 32],
    pub size_bytes: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub soft_expires_unix_ms: u64,
    pub hard_expires_unix_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CacheLookupResult {
    Fresh(CacheHit),
    StaleWhileRevalidate(CacheHit),
    MustRevalidate(CacheHit),
    Miss,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IncrementalCommitStats {
    pub css_reused: bool,
    pub reused_chunks: usize,
    pub reparsed_chunks: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CacheEntry {
    file_name: String,
    checksum: [u8; 32],
    size_bytes: u64,
    soft_expires_unix_ms: u64,
    hard_expires_unix_ms: u64,
    retention_expires_unix_ms: u64,
    no_cache: bool,
    last_access: u64,
    etag: Option<String>,
    last_modified: Option<String>,
    stylesheet_hashes: Vec<String>,
    subtree_hashes: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ArtifactEntry {
    file_name: String,
    size_bytes: u64,
    ref_count: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct CacheIndex {
    version: u32,
    access_clock: u64,
    pages: BTreeMap<String, CacheEntry>,
    spa_snapshots: BTreeMap<String, CacheEntry>,
    stylesheets: BTreeMap<String, ArtifactEntry>,
    subtrees: BTreeMap<String, ArtifactEntry>,
}

impl CacheIndex {
    fn entries(&self, kind: CacheRecordKind) -> &BTreeMap<String, CacheEntry> {
        match kind {
            CacheRecordKind::Page => &self.pages,
            CacheRecordKind::SpaSnapshot => &self.spa_snapshots,
        }
    }

    fn entries_mut(&mut self, kind: CacheRecordKind) -> &mut BTreeMap<String, CacheEntry> {
        match kind {
            CacheRecordKind::Page => &mut self.pages,
            CacheRecordKind::SpaSnapshot => &mut self.spa_snapshots,
        }
    }
}

struct CacheInner {
    root: PathBuf,
    policy: TtlPolicy,
    index: Mutex<CacheIndex>,
}

/// In-process parsed stylesheet reuse, keyed by the exact CSS bundle bytes.
#[derive(Default)]
pub struct StylesheetCache {
    indexes: Mutex<HashMap<[u8; 32], Arc<StylesheetIndex>>>,
}

impl StylesheetCache {
    /// Return a parsed stylesheet index for this exact bundle, or build it once.
    pub fn get_or_insert_with(
        &self,
        css_bundle: &[u8],
        build: impl FnOnce() -> StylesheetIndex,
    ) -> Result<Arc<StylesheetIndex>, CacheError> {
        let key = *blake3::hash(css_bundle).as_bytes();
        let mut indexes = self.indexes.lock().map_err(|_| CacheError::Poisoned)?;
        Ok(indexes.entry(key).or_insert_with(|| Arc::new(build())).clone())
    }

    pub fn get(&self, css_bundle: &[u8]) -> Result<Option<Arc<StylesheetIndex>>, CacheError> {
        let key = *blake3::hash(css_bundle).as_bytes();
        let indexes = self.indexes.lock().map_err(|_| CacheError::Poisoned)?;
        Ok(indexes.get(&key).cloned())
    }
}

/// Rebuild dense DOM handles from the final, post-splice preorder. Never merge
/// local fragment handle maps: IDs and duplicate `name` values are page-global.
pub fn rebuild_legacy_id_map(
    document: &ResolvedDocument,
) -> Result<(LegacyIdMap, HandleInterner), CacheError> {
    document.check().map_err(|error| CacheError::InvalidFragment(error.to_string()))?;
    let mut interner = HandleInterner::default();
    let map = LegacyIdMap::build(document, &mut interner);
    Ok((map, interner))
}

/// Thread-safe cache owner. The SGBIN bytes are immutable, content-validated files.
#[derive(Clone)]
pub struct IncrementalDiskCache {
    inner: Arc<CacheInner>,
}

impl std::fmt::Debug for IncrementalDiskCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IncrementalDiskCache")
            .field("root", &self.inner.root)
            .field("policy", &self.inner.policy.max_disk_bytes)
            .finish()
    }
}

impl IncrementalDiskCache {
    pub fn open(root: impl Into<PathBuf>, policy: TtlPolicy) -> Result<Self, CacheError> {
        let root = root.into();
        fs::create_dir_all(&root).map_err(CacheError::io)?;
        let index_path = root.join(INDEX_FILE);
        let mut index = match fs::read(&index_path) {
            Ok(bytes) => serde_json::from_slice::<CacheIndex>(&bytes)
                .ok()
                .filter(|index| index.version == INDEX_VERSION)
                .unwrap_or_default(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => CacheIndex::default(),
            Err(error) => return Err(CacheError::io(error)),
        };
        index.version = INDEX_VERSION;
        let cache = Self {
            inner: Arc::new(CacheInner {
                root,
                policy,
                index: Mutex::new(index),
            }),
        };
        cache.remove_temporary_files()?;
        cache.prune_expired(SystemTime::now())?;
        cache.collect_orphans()?;
        Ok(cache)
    }

    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    pub fn lookup(
        &self,
        key: &PartitionedCacheKey,
        kind: CacheRecordKind,
        now: SystemTime,
    ) -> Result<CacheLookupResult, CacheError> {
        self.prune_expired(now)?;
        let now_ms = unix_ms(now);
        let mut index = self.lock_index()?;
        let entry = match index.entries(kind).get(key.as_str()).cloned() {
            Some(entry) => entry,
            None => return Ok(CacheLookupResult::Miss),
        };
        let path = self.inner.root.join(directory_for(kind)).join(&entry.file_name);
        if !path.is_file() {
            index.entries_mut(kind).remove(key.as_str());
            self.decrement_artifacts(&mut index, &entry)?;
            self.persist_index(&index)?;
            drop(index);
            self.collect_orphans()?;
            return Ok(CacheLookupResult::Miss);
        }

        let is_fresh = !entry.no_cache && now_ms < entry.soft_expires_unix_ms;
        let is_stale_while_revalidate =
            !entry.no_cache && now_ms < entry.hard_expires_unix_ms;

        // Remove expired metadata before moving the HTTP validators into CacheHit.
        // This keeps the complete entry available for artifact ref-count updates.
        if !is_fresh
            && !is_stale_while_revalidate
            && now_ms >= entry.retention_expires_unix_ms
        {
            index.entries_mut(kind).remove(key.as_str());
            self.decrement_artifacts(&mut index, &entry)?;
            self.persist_index(&index)?;
            drop(index);
            self.collect_orphans()?;
            return Ok(CacheLookupResult::Miss);
        }

        index.access_clock = index.access_clock.saturating_add(1);
        let access_clock = index.access_clock;
        if let Some(entry) = index.entries_mut(kind).get_mut(key.as_str()) {
            entry.last_access = access_clock;
        }
        let hit = CacheHit {
            key: key.as_str().to_owned(),
            kind,
            path,
            checksum: entry.checksum,
            size_bytes: entry.size_bytes,
            etag: entry.etag,
            last_modified: entry.last_modified,
            soft_expires_unix_ms: entry.soft_expires_unix_ms,
            hard_expires_unix_ms: entry.hard_expires_unix_ms,
        };
        self.persist_index(&index)?;

        if is_fresh {
            Ok(CacheLookupResult::Fresh(hit))
        } else if is_stale_while_revalidate {
            Ok(CacheLookupResult::StaleWhileRevalidate(hit))
        } else {
            Ok(CacheLookupResult::MustRevalidate(hit))
        }
    }

    /// Store only explicitly selected UIAI output. no-store and Vary:* return
    /// before validation, directory creation, temporary files, or manifest writes.
    pub fn store(
        &self,
        key: &PartitionedCacheKey,
        bytes: &[u8],
        options: CacheStoreOptions,
        now: SystemTime,
    ) -> Result<CacheStoreResult, CacheError> {
        let (_, ttl) = parse_cache_control(
            options.cache_control.as_deref(),
            options.vary.as_deref(),
            self.inner.policy,
        );
        if ttl.bypass {
            return Ok(CacheStoreResult::Bypassed);
        }
        self.prune_expired(now)?;
        SceneGraphView::parse_zero_copy(bytes)
            .map_err(|error| CacheError::InvalidSgbin(error.to_string()))?;

        let checksum = *blake3::hash(bytes).as_bytes();
        let now_ms = unix_ms(now);
        let soft_expiry = now_ms.saturating_add(duration_ms(ttl.soft_ttl));
        let hard_expiry = now_ms.saturating_add(duration_ms(ttl.soft_ttl + ttl.stale_while_revalidate));
        let retention_expiry = now_ms.saturating_add(duration_ms(ttl.retention));
        let directory = directory_for(options.kind);
        // Include the content digest in the filename so an mmap opened by a
        // concurrent reader is never backed by a file overwritten in place.
        let file_name = format!("{}-{}.sgbin", key.as_str(), hex(&checksum));
        let blob_path = self.inner.root.join(directory).join(&file_name);

        // Write all payloads before changing the live metadata graph. Failed
        // writes can leave only unindexed files, which startup/normal GC removes.
        let stylesheet_hashes = self.persist_artifacts(
            &options.artifacts.stylesheets,
            STYLESHEET_DIR,
            "css",
        )?;
        let subtree_hashes = self.persist_artifacts(
            &options.artifacts.subtrees,
            SUBTREE_DIR,
            "subtree",
        )?;
        write_immutable_blob(&blob_path, bytes, checksum)?;

        let mut index = self.lock_index()?;
        let mut next = index.clone();
        let previous = next.entries_mut(options.kind).remove(key.as_str());

        for hash in &stylesheet_hashes {
            self.increment_artifact(
                &mut next.stylesheets,
                hash,
                &self.inner.root.join(STYLESHEET_DIR),
                "css",
            )?;
        }
        for hash in &subtree_hashes {
            self.increment_artifact(
                &mut next.subtrees,
                hash,
                &self.inner.root.join(SUBTREE_DIR),
                "subtree",
            )?;
        }
        if let Some(previous) = previous {
            self.decrement_artifacts(&mut next, &previous)?;
        }

        next.access_clock = next.access_clock.saturating_add(1);
        let last_access = next.access_clock;
        next.entries_mut(options.kind).insert(
            key.as_str().to_owned(),
            CacheEntry {
                file_name,
                checksum,
                size_bytes: bytes.len() as u64,
                soft_expires_unix_ms: soft_expiry,
                hard_expires_unix_ms: hard_expiry,
                retention_expires_unix_ms: retention_expiry.max(hard_expiry),
                no_cache: ttl.requires_revalidation && ttl.soft_ttl.is_zero(),
                last_access,
                etag: options.etag,
                last_modified: options.last_modified,
                stylesheet_hashes,
                subtree_hashes,
            },
        );
        self.evict_locked(&mut next)?;
        self.persist_index(&next)?;
        *index = next;
        drop(index);
        self.collect_orphans()?;
        Ok(CacheStoreResult::Stored {
            checksum,
            size_bytes: bytes.len() as u64,
        })
    }

    /// Remove entries whose retention TTL has elapsed and collect their
    /// unreferenced CSS/subtree artifacts. Called on open and normal access.
    pub fn prune_expired(&self, now: SystemTime) -> Result<usize, CacheError> {
        let now_ms = unix_ms(now);
        let mut index = self.lock_index()?;
        let mut next = index.clone();
        let mut expired = Vec::new();
        for (kind, entries) in [
            (CacheRecordKind::Page, &next.pages),
            (CacheRecordKind::SpaSnapshot, &next.spa_snapshots),
        ] {
            expired.extend(entries.iter()
                .filter(|(_, entry)| entry.retention_expires_unix_ms <= now_ms)
                .map(|(key, _)| (kind, key.clone())));
        }
        for (kind, key) in &expired {
            if let Some(entry) = next.entries_mut(*kind).remove(key) {
                self.decrement_artifacts(&mut next, &entry)?;
            }
        }
        if !expired.is_empty() {
            self.persist_index(&next)?;
            *index = next;
        }
        drop(index);
        if !expired.is_empty() {
            self.collect_orphans()?;
        }
        Ok(expired.len())
    }

    /// Update validators and expiry metadata after a real HTTP 304. The SGBIN
    /// file and artifact tables are not opened or rewritten.
    pub fn revalidate_304(
        &self,
        key: &PartitionedCacheKey,
        kind: CacheRecordKind,
        cache_control: Option<&str>,
        vary: Option<&str>,
        etag: Option<String>,
        last_modified: Option<String>,
        now: SystemTime,
    ) -> Result<bool, CacheError> {
        let (_, ttl) = parse_cache_control(cache_control, vary, self.inner.policy);
        let mut index = self.lock_index()?;
        let mut next = index.clone();
        if ttl.bypass {
            if let Some(entry) = next.entries_mut(kind).remove(key.as_str()) {
                self.decrement_artifacts(&mut next, &entry)?;
                self.persist_index(&next)?;
                *index = next;
                drop(index);
                self.collect_orphans()?;
            }
            return Ok(false);
        }
        let now_ms = unix_ms(now);
        let Some(entry) = next.entries_mut(kind).get_mut(key.as_str()) else {
            return Ok(false);
        };
        entry.soft_expires_unix_ms = now_ms.saturating_add(duration_ms(ttl.soft_ttl));
        entry.hard_expires_unix_ms =
            now_ms.saturating_add(duration_ms(ttl.soft_ttl + ttl.stale_while_revalidate));
        entry.retention_expires_unix_ms =
            now_ms.saturating_add(duration_ms(ttl.retention)).max(entry.hard_expires_unix_ms);
        entry.no_cache = ttl.requires_revalidation && ttl.soft_ttl.is_zero();
        if etag.is_some() {
            entry.etag = etag;
        }
        if last_modified.is_some() {
            entry.last_modified = last_modified;
        }
        next.access_clock = next.access_clock.saturating_add(1);
        let clock = next.access_clock;
        if let Some(entry) = next.entries_mut(kind).get_mut(key.as_str()) {
            entry.last_access = clock;
        }
        self.persist_index(&next)?;
        *index = next;
        Ok(true)
    }

    /// Remove one page or SPA snapshot and release its artifact references.
    /// Used when a newer network response is explicitly non-cacheable or changes
    /// representation, so an older SGBIN entry cannot be selected again.
    pub fn remove(
        &self,
        key: &PartitionedCacheKey,
        kind: CacheRecordKind,
    ) -> Result<bool, CacheError> {
        let mut index = self.lock_index()?;
        let mut next = index.clone();
        let Some(entry) = next.entries_mut(kind).remove(key.as_str()) else {
            return Ok(false);
        };
        self.decrement_artifacts(&mut next, &entry)?;
        self.persist_index(&next)?;
        *index = next;
        drop(index);
        self.collect_orphans()?;
        Ok(true)
    }

    /// Atomically replace one page after a 200 response. Content-addressed CSS
    /// and semantic chunks shared with the old generation are retained.
    pub fn commit_incremental_update(
        &self,
        key: &PartitionedCacheKey,
        bytes: &[u8],
        options: CacheStoreOptions,
        now: SystemTime,
    ) -> Result<(CacheStoreResult, IncrementalCommitStats), CacheError> {
        let old = {
            let index = self.lock_index()?;
            index.entries(options.kind).get(key.as_str()).cloned()
        };
        let new_css: HashSet<_> = options
            .artifacts
            .stylesheets
            .iter()
            .map(|bytes| hex(blake3::hash(bytes).as_bytes()))
            .collect();
        let new_subtrees: HashSet<_> = options
            .artifacts
            .subtrees
            .iter()
            .map(|bytes| hex(blake3::hash(bytes).as_bytes()))
            .collect();
        let old_css: HashSet<_> = old
            .as_ref()
            .map(|entry| entry.stylesheet_hashes.iter().cloned().collect())
            .unwrap_or_default();
        let old_subtrees: HashSet<_> = old
            .as_ref()
            .map(|entry| entry.subtree_hashes.iter().cloned().collect())
            .unwrap_or_default();
        let reused_css = new_css.intersection(&old_css).count();
        let reused_chunks = new_subtrees.intersection(&old_subtrees).count();
        let reparsed_chunks = new_subtrees.len().saturating_sub(reused_chunks);
        let css_reused = !new_css.is_empty() && reused_css == new_css.len();

        let result = self.store(key, bytes, options, now)?;
        Ok((
            result,
            IncrementalCommitStats {
                css_reused,
                reused_chunks,
                reparsed_chunks,
            },
        ))
    }

    /// Verify a cache hit before exposing it to a parser. A failed digest or
    /// SGBIN validation is a miss, never a panic.
    pub fn read_verified(&self, hit: &CacheHit) -> Result<Option<Vec<u8>>, CacheError> {
        let mut file = match File::open(&hit.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.remove_file_entry(&hit.key, hit.kind)?;
                return Ok(None);
            },
            Err(error) => return Err(CacheError::io(error)),
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(CacheError::io)?;
        if blake3::hash(&bytes).as_bytes() != &hit.checksum
            || SceneGraphView::parse_zero_copy(&bytes).is_err()
        {
            self.remove_file_entry(&hit.key, hit.kind)?;
            return Ok(None);
        }
        Ok(Some(bytes))
    }

    pub fn stylesheet_path(&self, hash: &str) -> PathBuf {
        self.inner.root.join(STYLESHEET_DIR).join(format!("{hash}.css"))
    }

    pub fn subtree_path(&self, hash: &str) -> PathBuf {
        self.inner.root.join(SUBTREE_DIR).join(format!("{hash}.subtree"))
    }

    pub fn clear(&self) -> Result<(), CacheError> {
        let mut index = self.lock_index()?;
        index.pages.clear();
        index.spa_snapshots.clear();
        index.stylesheets.clear();
        index.subtrees.clear();
        self.persist_index(&index)?;
        drop(index);
        for directory in [PAGE_DIR, SPA_DIR, STYLESHEET_DIR, SUBTREE_DIR] {
            let path = self.inner.root.join(directory);
            if path.exists() {
                fs::remove_dir_all(&path).map_err(CacheError::io)?;
            }
        }
        Ok(())
    }

    fn remove_file_entry(&self, key: &str, kind: CacheRecordKind) -> Result<(), CacheError> {
        let mut index = self.lock_index()?;
        if let Some(entry) = index.entries_mut(kind).remove(key) {
            self.decrement_artifacts(&mut index, &entry)?;
        }
        self.persist_index(&index)?;
        drop(index);
        self.collect_orphans()
    }

    fn persist_artifacts(
        &self,
        artifacts: &[Vec<u8>],
        directory: &str,
        extension: &str,
    ) -> Result<Vec<String>, CacheError> {
        if artifacts.is_empty() {
            return Ok(Vec::new());
        }
        let mut hashes = Vec::with_capacity(artifacts.len());
        let mut seen = HashSet::new();
        for bytes in artifacts {
            let hash = hex(blake3::hash(bytes).as_bytes());
            if seen.insert(hash.clone()) {
                let path = self.inner.root.join(directory).join(format!("{hash}.{extension}"));
                let valid = fs::read(&path)
                    .ok()
                    .is_some_and(|existing| blake3::hash(&existing).as_bytes() == blake3::hash(bytes).as_bytes());
                if !valid {
                    let _ = fs::remove_file(&path);
                    write_atomic(&path, bytes)?;
                }
                hashes.push(hash);
            }
        }
        Ok(hashes)
    }

    fn increment_artifact(
        &self,
        table: &mut BTreeMap<String, ArtifactEntry>,
        hash: &str,
        directory: &Path,
        extension: &str,
    ) -> Result<(), CacheError> {
        let entry = table.entry(hash.to_owned()).or_insert_with(|| ArtifactEntry {
            file_name: format!("{hash}.{extension}"),
            size_bytes: fs::metadata(directory.join(format!("{hash}.{extension}")))
                .map(|metadata| metadata.len())
                .unwrap_or_default(),
            ref_count: 0,
        });
        entry.ref_count = entry.ref_count.saturating_add(1);
        Ok(())
    }

    fn decrement_artifacts(&self, index: &mut CacheIndex, entry: &CacheEntry) -> Result<(), CacheError> {
        for hash in &entry.stylesheet_hashes {
            if let Some(artifact) = index.stylesheets.get_mut(hash) {
                artifact.ref_count = artifact.ref_count.saturating_sub(1);
            }
        }
        for hash in &entry.subtree_hashes {
            if let Some(artifact) = index.subtrees.get_mut(hash) {
                artifact.ref_count = artifact.ref_count.saturating_sub(1);
            }
        }
        Ok(())
    }

    fn evict_locked(&self, index: &mut CacheIndex) -> Result<(), CacheError> {
        loop {
            let total = managed_bytes(index);
            if total <= self.inner.policy.max_disk_bytes {
                break;
            }
            let candidate = index
                .pages
                .iter()
                .map(|(key, value)| (CacheRecordKind::Page, key.clone(), value.last_access))
                .chain(index.spa_snapshots.iter().map(|(key, value)| {
                    (CacheRecordKind::SpaSnapshot, key.clone(), value.last_access)
                }))
                .min_by_key(|(_, _, last_access)| *last_access);
            let Some((kind, key, _)) = candidate else {
                break;
            };
            if let Some(entry) = index.entries_mut(kind).remove(&key) {
                self.decrement_artifacts(index, &entry)?;
            }
        }
        Ok(())
    }

    fn remove_temporary_files(&self) -> Result<(), CacheError> {
        for entry in fs::read_dir(&self.inner.root).map_err(CacheError::io)? {
            let entry = entry.map_err(CacheError::io)?;
            if entry.file_type().map_err(CacheError::io)?.is_dir() {
                for file in fs::read_dir(entry.path()).map_err(CacheError::io)? {
                    let file = file.map_err(CacheError::io)?;
                    if file.file_name().to_string_lossy().ends_with(".tmp") {
                        let _ = fs::remove_file(file.path());
                    }
                }
            } else if entry.file_name().to_string_lossy().ends_with(".tmp") {
                let _ = fs::remove_file(entry.path());
            }
        }
        Ok(())
    }

    fn collect_orphans(&self) -> Result<(), CacheError> {
        let mut index = self.lock_index()?;
        let stylesheet_count = index.stylesheets.len();
        let subtree_count = index.subtrees.len();
        index.stylesheets.retain(|_, entry| entry.ref_count != 0);
        index.subtrees.retain(|_, entry| entry.ref_count != 0);
        if index.stylesheets.len() != stylesheet_count || index.subtrees.len() != subtree_count {
            // Publish the reduced reference graph before deleting any payload.
            self.persist_index(&index)?;
        }
        self.collect_directory_orphans(PAGE_DIR, index.pages.values().map(|v| v.file_name.as_str()))?;
        self.collect_directory_orphans(SPA_DIR, index.spa_snapshots.values().map(|v| v.file_name.as_str()))?;
        self.collect_directory_orphans(STYLESHEET_DIR, index.stylesheets.values().map(|v| v.file_name.as_str()))?;
        self.collect_directory_orphans(SUBTREE_DIR, index.subtrees.values().map(|v| v.file_name.as_str()))?;
        Ok(())
    }

    fn collect_directory_orphans<'a>(
        &self,
        directory: &str,
        live_files: impl Iterator<Item = &'a str>,
    ) -> Result<(), CacheError> {
        let live: HashSet<_> = live_files.collect();
        let path = self.inner.root.join(directory);
        if !path.exists() {
            return Ok(());
        }
        for item in fs::read_dir(path).map_err(CacheError::io)? {
            let item = item.map_err(CacheError::io)?;
            if item.file_type().map_err(CacheError::io)?.is_file()
                && !live.contains(item.file_name().to_string_lossy().as_ref())
            {
                let _ = fs::remove_file(item.path());
            }
        }
        Ok(())
    }

    fn lock_index(&self) -> Result<std::sync::MutexGuard<'_, CacheIndex>, CacheError> {
        self.inner.index.lock().map_err(|_| CacheError::Poisoned)
    }

    fn persist_index(&self, index: &CacheIndex) -> Result<(), CacheError> {
        let bytes = serde_json::to_vec(index).map_err(|error| CacheError::Metadata(error.to_string()))?;
        write_atomic(&self.inner.root.join(INDEX_FILE), &bytes)
    }
}

fn managed_bytes(index: &CacheIndex) -> u64 {
    index
        .pages
        .values()
        .chain(index.spa_snapshots.values())
        .map(|entry| entry.size_bytes)
        .sum::<u64>()
        .saturating_add(
            index.stylesheets.values().filter(|entry| entry.ref_count != 0).map(|entry| entry.size_bytes).sum(),
        )
        .saturating_add(
            index.subtrees.values().filter(|entry| entry.ref_count != 0).map(|entry| entry.size_bytes).sum(),
        )
}

fn directory_for(kind: CacheRecordKind) -> &'static str {
    match kind {
        CacheRecordKind::Page => PAGE_DIR,
        CacheRecordKind::SpaSnapshot => SPA_DIR,
    }
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn unix_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn write_immutable_blob(path: &Path, bytes: &[u8], checksum: [u8; 32]) -> Result<(), CacheError> {
    if path.exists() {
        let existing = fs::read(path).map_err(CacheError::io)?;
        if blake3::hash(&existing).as_bytes() == &checksum {
            return Ok(());
        }
        fs::remove_file(path).map_err(CacheError::io)?;
    }
    write_atomic(path, bytes)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), CacheError> {
    let parent = path.parent().ok_or(CacheError::InvalidPath)?;
    fs::create_dir_all(parent).map_err(CacheError::io)?;
    let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name().and_then(|name| name.to_str()).unwrap_or("cache"),
        std::process::id(),
        sequence
    ));
    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        return Err(CacheError::io(error));
    }
    Ok(())
}

#[derive(Debug)]
pub enum CacheError {
    Io(String),
    InvalidSgbin(String),
    Metadata(String),
    Poisoned,
    InvalidPath,
    InvalidFragment(String),
}

impl CacheError {
    fn io(error: io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl std::fmt::Display for CacheError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for CacheError {}

impl From<SgbinError> for CacheError {
    fn from(error: SgbinError) -> Self {
        Self::InvalidSgbin(error.to_string())
    }
}

/// One cached subtree that replaces the node with the same stable identity.
pub struct SubtreeFragment {
    pub target_stable_id: u32,
    /// A valid resolved document containing a node with target_stable_id.
    pub document: ResolvedDocument,
}

/// Rebuild a canonical SGBIN v1.1 blob. String, property, signal and node
/// references are regenerated by the canonical writer after safe remapping.
pub fn splice_fragments_to_sgbin(
    shell: &ResolvedDocument,
    fragments: &[SubtreeFragment],
) -> Result<Vec<u8>, CacheError> {
    splice_with_shell(shell, fragments)?.write_sgbin().map_err(CacheError::from)
}

pub fn splice_with_shell<'a>(
    shell: &'a ResolvedDocument,
    fragments: &'a [SubtreeFragment],
) -> Result<ResolvedDocument, CacheError> {
    shell.check().map_err(|error| CacheError::InvalidFragment(error.to_string()))?;
    let mut replacements = HashMap::new();
    for fragment in fragments {
        fragment.document.check().map_err(|error| CacheError::InvalidFragment(error.to_string()))?;
        if fragment.target_stable_id == shell.nodes[0].stable_id
            || replacements.insert(fragment.target_stable_id, fragment).is_some()
        {
            return Err(CacheError::InvalidFragment("duplicate or root replacement target".to_owned()));
        }
        if !shell.nodes.iter().any(|node| node.stable_id == fragment.target_stable_id)
            || !fragment.document.nodes.iter().any(|node| node.stable_id == fragment.target_stable_id)
        {
            return Err(CacheError::InvalidFragment("replacement stable identity is missing".to_owned()));
        }
    }

    let mut output = ResolvedDocument::new();
    output.nodes.clear();
    output.signals = shell.signals.clone();
    output.canonical_source = shell.canonical_source.clone();
    output.report = shell.report.clone();
    let mut source_maps = Vec::new();
    let mut shell_map = SourceMap {
        document: shell,
        node_map: HashMap::new(),
        reference_aliases: HashMap::new(),
        signal_base: 0,
        append_class_bindings: true,
    };
    append_shell_node(
        shell,
        0,
        &replacements,
        &mut output,
        &mut shell_map,
        &mut source_maps,
    )?;
    source_maps.push(shell_map);

    for source in &source_maps {
        for (&source_index, &target_index) in &source.node_map {
            patch_node_references(
                &mut output.nodes[target_index],
                source,
            )?;
            let stable_id = source.document.nodes[source_index].stable_id;
            if source.append_class_bindings {
                for binding in source.document.class_state_map.entries()
                    .iter()
                    .filter(|binding| binding.stable_node_id == stable_id)
                {
                    let mut binding = binding.clone();
                    binding.signal_index = binding.signal_index
                        .checked_add(source.signal_base)
                        .ok_or_else(|| CacheError::InvalidFragment("signal index overflow".to_owned()))?;
                    output.class_state_map.insert(binding);
                }
            }
        }
    }

    for fragment in fragments {
        output.report.entries.extend(fragment.document.report.entries.clone());
    }
    output.check().map_err(|error| CacheError::InvalidFragment(error.to_string()))?;
    Ok(output)
}

struct SourceMap<'a> {
    document: &'a ResolvedDocument,
    node_map: HashMap<usize, usize>,
    reference_aliases: HashMap<usize, usize>,
    signal_base: u32,
    append_class_bindings: bool,
}

fn append_shell_node<'a>(
    document: &'a ResolvedDocument,
    source_index: usize,
    replacements: &HashMap<u32, &'a SubtreeFragment>,
    output: &mut ResolvedDocument,
    shell_map: &mut SourceMap<'a>,
    fragment_maps: &mut Vec<SourceMap<'a>>,
) -> Result<usize, CacheError> {
    let source_node = document.nodes.get(source_index)
        .ok_or_else(|| CacheError::InvalidFragment("shell child index out of bounds".to_owned()))?;
    if let Some(fragment) = replacements.get(&source_node.stable_id) {
        let target_index = fragment.document.nodes.iter()
            .position(|node| node.stable_id == fragment.target_stable_id)
            .ok_or_else(|| CacheError::InvalidFragment("fragment target is absent".to_owned()))?;
        let signal_base = u32::try_from(output.signals.len())
            .map_err(|_| CacheError::InvalidFragment("signal table overflow".to_owned()))?;
        let mut signals = fragment.document.signals.clone();
        for signal in &mut signals {
            if signal.source_signal != u32::MAX {
                signal.source_signal = signal.source_signal.checked_add(signal_base)
                    .ok_or_else(|| CacheError::InvalidFragment("signal source overflow".to_owned()))?;
            }
        }
        output.signals.extend(signals);
        let mut fragment_map = SourceMap {
            document: &fragment.document,
            node_map: HashMap::new(),
            reference_aliases: HashMap::new(),
            signal_base,
            append_class_bindings: true,
        };
        let target = append_plain_subtree(
            &fragment.document,
            target_index,
            output,
            &mut fragment_map,
        )?;
        // A fragment may refer to its own local document root (index zero).
        // In the merged page that root aliases the replacement subtree root.
        fragment_map.reference_aliases.insert(0, target);
        shell_map.reference_aliases.insert(source_index, target);
        fragment_maps.push(fragment_map);
        return Ok(target);
    }

    let target_index = output.nodes.len();
    let mut node = source_node.clone();
    let children = std::mem::take(&mut node.children);
    output.nodes.push(node);
    shell_map.node_map.insert(source_index, target_index);
    for child in children {
        let child_target = append_shell_node(
            document,
            child,
            replacements,
            output,
            shell_map,
            fragment_maps,
        )?;
        output.nodes[target_index].children.push(child_target);
    }
    Ok(target_index)
}

fn append_plain_subtree<'a>(
    document: &'a ResolvedDocument,
    source_index: usize,
    output: &mut ResolvedDocument,
    source_map: &mut SourceMap<'a>,
) -> Result<usize, CacheError> {
    let source_node = document.nodes.get(source_index)
        .ok_or_else(|| CacheError::InvalidFragment("fragment child index out of bounds".to_owned()))?;
    let target_index = output.nodes.len();
    let mut node = source_node.clone();
    let children = std::mem::take(&mut node.children);
    output.nodes.push(node);
    source_map.node_map.insert(source_index, target_index);
    for child in children {
        let child_target = append_plain_subtree(document, child, output, source_map)?;
        output.nodes[target_index].children.push(child_target);
    }
    Ok(target_index)
}

fn patch_node_references(
    node: &mut SceneNode,
    source: &SourceMap<'_>,
) -> Result<(), CacheError> {
    for property in &mut node.properties {
        match &mut property.value {
            PropertyValue::NodeRef(index) => {
                let source_index = *index as usize;
                let target = source.node_map.get(&source_index)
                    .or_else(|| source.reference_aliases.get(&source_index))
                    .copied()
                    .ok_or_else(|| CacheError::InvalidFragment(
                        "NodeRef points outside the retained source subtree".to_owned(),
                    ))?;
                *index = u32::try_from(target)
                    .map_err(|_| CacheError::InvalidFragment("NodeRef index overflow".to_owned()))?;
            },
            PropertyValue::SignalRef(index) => {
                *index = index.checked_add(source.signal_base)
                    .ok_or_else(|| CacheError::InvalidFragment("SignalRef index overflow".to_owned()))?;
            },
            _ => {},
        }
    }
    Ok(())
}

/// A semantic HTML chunk discovered without a DOM allocation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SemanticChunk {
    pub tag: String,
    pub id: Option<String>,
    pub byte_start: usize,
    pub byte_end: usize,
    pub ancestor_selector_chain: String,
}

impl SemanticChunk {
    pub fn raw_html<'a>(&self, source: &'a str) -> &'a str {
        &source[self.byte_start..self.byte_end]
    }

    pub fn subtree_key(
        &self,
        converter_version: &str,
        css_bundle_hash: &[u8; 32],
        inherited_style_hash: &[u8; 32],
        source: &str,
    ) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hash_field(&mut hasher, converter_version.as_bytes());
        hash_field(&mut hasher, css_bundle_hash);
        hash_field(&mut hasher, self.ancestor_selector_chain.as_bytes());
        hash_field(&mut hasher, inherited_style_hash);
        hash_field(&mut hasher, self.raw_html(source).as_bytes());
        *hasher.finalize().as_bytes()
    }
}

#[derive(Clone, Debug)]
struct OpenTag {
    name: String,
    start: usize,
    id: Option<String>,
    selector: String,
    ancestor_selector_chain: String,
    selected: bool,
}

/// Scan semantic regions with a single forward pass. Closing tags match the
/// nearest open tag of the same name, so nested sections/articles remain distinct.
pub fn scan_semantic_chunks(html: &str) -> Vec<SemanticChunk> {
    const SEMANTIC: &[&str] = &["header", "nav", "main", "section", "article", "footer", "aside"];
    let mut stack: Vec<OpenTag> = Vec::new();
    let mut chunks = Vec::new();
    let mut cursor = 0;
    while let Some(relative) = html[cursor..].find('<') {
        let start = cursor + relative;
        if html[start..].starts_with("<!--") {
            if let Some(end) = html[start + 4..].find("-->") {
                cursor = start + 4 + end + 3;
                continue;
            }
            break;
        }
        let Some(tag) = parse_tag(html, start) else {
            cursor = start + 1;
            continue;
        };
        cursor = tag.end;
        if tag.name.is_empty() || tag.declaration {
            continue;
        }
        if tag.closing {
            if let Some(position) = stack.iter().rposition(|open| open.name == tag.name) {
                let completed: Vec<_> = stack.drain(position..).collect();
                for open in completed.into_iter().rev() {
                    if open.selected {
                        chunks.push(SemanticChunk {
                            tag: open.name,
                            id: open.id,
                            byte_start: open.start,
                            byte_end: tag.end,
                            ancestor_selector_chain: open.ancestor_selector_chain,
                        });
                    }
                }
            }
            continue;
        }

        let depth = stack.len();
        let id = tag.attributes.get("id").cloned();
        let selected = SEMANTIC.contains(&tag.name.as_str()) || (id.is_some() && depth <= 3);
        let ancestor_selector_chain = stack.iter()
            .map(|open| open.selector.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        // This is a deterministic selector-context fingerprint, not CSS text.
        // Include every source attribute so attribute selectors and inherited
        // selector context cannot collide merely because tag/id/class match.
        let selector = selector_context_fingerprint(&tag.name, &tag.attributes);
        let open = OpenTag {
            name: tag.name.clone(),
            start,
            id,
            selector,
            ancestor_selector_chain,
            selected,
        };
        if tag.self_closing || is_void_tag(&tag.name) {
            if selected {
                chunks.push(SemanticChunk {
                    tag: open.name,
                    id: open.id,
                    byte_start: start,
                    byte_end: tag.end,
                    ancestor_selector_chain: open.ancestor_selector_chain,
                });
            }
        } else {
            stack.push(open);
            if tag.name == "plaintext" {
                // HTML plaintext has no closing-tag state.
                break;
            }
            if let Some(end_tag) = raw_text_end_tag(&tag.name) {
                // Raw-text and RCDATA contents are text, even when they contain
                // strings that look like semantic HTML tags.
                let Some(end_tag_start) = find_raw_text_closing_tag(html, cursor, end_tag) else {
                    break;
                };
                cursor = end_tag_start;
            }
        }
    }
    chunks.sort_by_key(|chunk| (chunk.byte_start, std::cmp::Reverse(chunk.byte_end)));
    chunks
}

fn selector_context_fingerprint(
    tag_name: &str,
    attributes: &BTreeMap<String, String>,
) -> String {
    fn push_field(output: &mut String, marker: char, value: &str) {
        output.push(marker);
        output.push_str(&value.len().to_string());
        output.push(':');
        output.push_str(value);
    }

    let mut output = String::new();
    push_field(&mut output, 'T', tag_name);
    for (name, value) in attributes {
        push_field(&mut output, 'A', name);
        push_field(&mut output, 'V', value);
    }
    output
}

fn raw_text_end_tag(name: &str) -> Option<&'static [u8]> {
    match name {
        "script" => Some(b"</script"),
        "style" => Some(b"</style"),
        "textarea" => Some(b"</textarea"),
        "title" => Some(b"</title"),
        "xmp" => Some(b"</xmp"),
        "iframe" => Some(b"</iframe"),
        "noembed" => Some(b"</noembed"),
        "noframes" => Some(b"</noframes"),
        "noscript" => Some(b"</noscript"),
        _ => None,
    }
}

fn find_raw_text_closing_tag(input: &str, start: usize, end_tag: &[u8]) -> Option<usize> {
    let bytes = input.as_bytes();
    let haystack = bytes.get(start..)?;
    haystack
        .windows(end_tag.len())
        .enumerate()
        .find_map(|(offset, candidate)| {
            if !candidate.eq_ignore_ascii_case(end_tag) {
                return None;
            }
            let after = bytes.get(start + offset + end_tag.len()).copied()?;
            (after == b'>' || after == b'/' || after.is_ascii_whitespace())
                .then_some(start + offset)
        })
}

struct ParsedTag {
    end: usize,
    name: String,
    closing: bool,
    self_closing: bool,
    declaration: bool,
    attributes: BTreeMap<String, String>,
}

fn parse_tag(input: &str, start: usize) -> Option<ParsedTag> {
    let bytes = input.as_bytes();
    if bytes.get(start) != Some(&b'<') {
        return None;
    }
    let mut cursor = start + 1;
    let closing = bytes.get(cursor) == Some(&b'/');
    if closing {
        cursor += 1;
    }
    let declaration = bytes.get(cursor).is_some_and(|byte| matches!(*byte, b'!' | b'?'));
    if declaration {
        let end = find_tag_end(input, cursor)?;
        return Some(ParsedTag {
            end: end + 1,
            name: String::new(),
            closing,
            self_closing: false,
            declaration: true,
            attributes: BTreeMap::new(),
        });
    }
    let name_start = cursor;
    while bytes.get(cursor).is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b':' | b'_')) {
        cursor += 1;
    }
    if cursor == name_start {
        return None;
    }
    let name = input[name_start..cursor].to_ascii_lowercase();
    let end = find_tag_end(input, cursor)?;
    let mut attr_cursor = cursor;
    let mut attributes = BTreeMap::new();
    while attr_cursor < end {
        while attr_cursor < end && (bytes[attr_cursor].is_ascii_whitespace() || bytes[attr_cursor] == b'/') {
            attr_cursor += 1;
        }
        let attr_start = attr_cursor;
        while attr_cursor < end && !bytes[attr_cursor].is_ascii_whitespace()
            && !matches!(bytes[attr_cursor], b'=' | b'/' | b'>')
        {
            attr_cursor += 1;
        }
        if attr_cursor == attr_start {
            attr_cursor += 1;
            continue;
        }
        let attr_name = input[attr_start..attr_cursor].to_ascii_lowercase();
        while attr_cursor < end && bytes[attr_cursor].is_ascii_whitespace() {
            attr_cursor += 1;
        }
        let mut value = String::new();
        if attr_cursor < end && bytes[attr_cursor] == b'=' {
            attr_cursor += 1;
            while attr_cursor < end && bytes[attr_cursor].is_ascii_whitespace() {
                attr_cursor += 1;
            }
            if attr_cursor < end && matches!(bytes[attr_cursor], b'"' | b'\'') {
                let quote = bytes[attr_cursor];
                attr_cursor += 1;
                let value_start = attr_cursor;
                while attr_cursor < end && bytes[attr_cursor] != quote {
                    attr_cursor += 1;
                }
                value = input[value_start..attr_cursor].to_owned();
                attr_cursor = (attr_cursor + 1).min(end);
            } else {
                let value_start = attr_cursor;
                while attr_cursor < end
                    && !bytes[attr_cursor].is_ascii_whitespace()
                    && bytes[attr_cursor] != b'>'
                    && !(bytes[attr_cursor] == b'/' && bytes.get(attr_cursor + 1) == Some(&b'>'))
                {
                    attr_cursor += 1;
                }
                value = input[value_start..attr_cursor].to_owned();
            }
        }
        attributes.entry(attr_name).or_insert(value);
    }
    let self_closing = input[cursor..end].trim_end().ends_with('/');
    Some(ParsedTag {
        end: end + 1,
        name,
        closing,
        self_closing,
        declaration: false,
        attributes,
    })
}

fn find_tag_end(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut quote = None;
    for (offset, byte) in bytes.iter().enumerate().skip(start) {
        if let Some(current) = quote {
            if *byte == current {
                quote = None;
            }
        } else if matches!(*byte, b'"' | b'\'') {
            quote = Some(*byte);
        } else if *byte == b'>' {
            return Some(offset);
        }
    }
    None
}

fn is_void_tag(name: &str) -> bool {
    matches!(
        name,
        "area" | "base" | "br" | "col" | "embed" | "hr" | "img" | "input" | "link"
            | "meta" | "param" | "source" | "track" | "wbr"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NodeKind, Property, SceneNode};

    fn test_key(site: &str) -> PartitionedCacheKey {
        PartitionedCacheKey::new(&PartitionKeyInput {
            converter_version: CONVERTER_VERSION.to_owned(),
            top_level_site: site.to_owned(),
            frame_origin: "https://frame.example".to_owned(),
            is_cross_site: false,
            dpr_milli: 1000,
            color_scheme: "light".to_owned(),
            vary_digest: [7; 32],
            normalized_url: "https://frame.example/app".to_owned(),
        })
    }

    fn valid_sgbin() -> Vec<u8> {
        let mut document = ResolvedDocument::new();
        document.nodes[0].set_property(Property::new("title", PropertyValue::String("cache test".to_owned())));
        document.write_sgbin().unwrap()
    }

    #[test]
    fn partitioned_key_isolated_by_top_level_site_and_other_dimensions() {
        assert_ne!(test_key("https://a.example"), test_key("https://b.example"));
        let first = test_key("https://a.example");
        let mut input = PartitionKeyInput {
            converter_version: CONVERTER_VERSION.to_owned(),
            top_level_site: "https://a.example".to_owned(),
            frame_origin: "https://frame.example".to_owned(),
            is_cross_site: false,
            dpr_milli: 1000,
            color_scheme: "light".to_owned(),
            vary_digest: [7; 32],
            normalized_url: "https://frame.example/app".to_owned(),
        };
        input.dpr_milli = 1500;
        assert_ne!(first, PartitionedCacheKey::new(&input));
    }

    #[test]
    fn vary_digest_distinguishes_absent_headers_from_present_empty_values() {
        let absent = BTreeMap::new();
        let mut present_empty = BTreeMap::new();
        present_empty.insert("accept-language".to_owned(), String::new());

        assert_ne!(
            digest_vary_headers(Some("Accept-Language"), &absent),
            digest_vary_headers(Some("accept-language"), &present_empty),
        );
    }

    #[test]
    fn cache_control_honours_no_store_no_cache_max_age_and_swr() {
        let policy = TtlPolicy::default();
        let (no_store, no_store_ttl) = parse_cache_control(Some("public, no-store"), None, policy);
        assert!(no_store.no_store);
        assert!(no_store_ttl.bypass);

        let (_, no_cache_ttl) = parse_cache_control(Some("no-cache"), None, policy);
        assert_eq!(no_cache_ttl.soft_ttl, Duration::ZERO);
        assert!(no_cache_ttl.requires_revalidation);

        let (_, swr_ttl) = parse_cache_control(
            Some("max-age=120, stale-while-revalidate=900"),
            Some("accept-language"),
            policy,
        );
        assert_eq!(swr_ttl.soft_ttl, Duration::from_secs(120));
        assert_eq!(swr_ttl.stale_while_revalidate, Duration::from_secs(900));
    }

    #[test]
    fn scanner_handles_nested_same_name_tags_without_crossing_boundaries() {
        let html = "<main><section id='outer'><section id='inner'>x</section>y</section></main>";
        let chunks = scan_semantic_chunks(html);
        let sections: Vec<_> = chunks.iter().filter(|chunk| chunk.tag == "section").collect();
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].raw_html(html), "<section id='outer'><section id='inner'>x</section>y</section>");
        assert_eq!(sections[1].raw_html(html), "<section id='inner'>x</section>");
        assert!(chunks.iter().any(|chunk| chunk.tag == "main"));
    }

    #[test]
    fn malformed_or_duplicated_max_age_is_never_treated_as_fresh() {
        let policy = TtlPolicy::default();

        let (_, malformed) = parse_cache_control(Some("max-age=not-a-number"), None, policy);
        assert_eq!(malformed.soft_ttl, Duration::ZERO);
        assert!(malformed.requires_revalidation);

        let (_, duplicate) = parse_cache_control(Some("max-age=30, max-age=60"), None, policy);
        assert_eq!(duplicate.soft_ttl, Duration::ZERO);
        assert!(duplicate.requires_revalidation);

        let (_, malformed_swr) = parse_cache_control(
            Some("max-age=30, stale-while-revalidate=invalid"),
            None,
            policy,
        );
        assert_eq!(malformed_swr.soft_ttl, Duration::from_secs(30));
        assert_eq!(malformed_swr.stale_while_revalidate, Duration::ZERO);
        assert!(!malformed_swr.requires_revalidation);
    }

    #[test]
    fn scanner_ignores_markup_like_text_inside_raw_text_elements() {
        let html = concat!(
            "<main>",
            "<script>const template = '<article id=\\\"fake\\\">no</article>';</script>",
            "<style>.x::after { content: '<section id=\\\"fake-style\\\">'; }</style>",
            "<textarea><article id=\\\"fake-textarea\\\">no</article></textarea>",
            "<article id='real'>yes</article>",
            "</main>",
        );
        let chunks = scan_semantic_chunks(html);

        assert!(chunks.iter().any(|chunk| chunk.id.as_deref() == Some("real")));
        assert!(!chunks.iter().any(|chunk| chunk.id.as_deref() == Some("fake")));
        assert!(!chunks.iter().any(|chunk| chunk.id.as_deref() == Some("fake-style")));
        assert!(!chunks.iter().any(|chunk| chunk.id.as_deref() == Some("fake-textarea")));
    }

    #[test]
    fn scanner_fingerprints_all_ancestor_attributes() {
        let first = "<body data-theme='light'><main><article id='story'>same</article></main></body>";
        let second = "<body data-theme='dark'><main><article id='story'>same</article></main></body>";
        let first_chunk = scan_semantic_chunks(first)
            .into_iter()
            .find(|chunk| chunk.tag == "article")
            .unwrap();
        let second_chunk = scan_semantic_chunks(second)
            .into_iter()
            .find(|chunk| chunk.tag == "article")
            .unwrap();

        assert_ne!(first_chunk.ancestor_selector_chain, second_chunk.ancestor_selector_chain);
        assert_ne!(
            first_chunk.subtree_key(CONVERTER_VERSION, &[1; 32], &[2; 32], first),
            second_chunk.subtree_key(CONVERTER_VERSION, &[1; 32], &[2; 32], second),
        );
    }

    #[test]
    fn scanner_preserves_unquoted_self_closing_attribute_boundaries() {
        let html = "<main><div id=card class=selected/><article id='real'>yes</article></main>";
        let chunks = scan_semantic_chunks(html);
        let card = chunks
            .iter()
            .find(|chunk| chunk.id.as_deref() == Some("card"))
            .unwrap();

        assert_eq!(card.raw_html(html), "<div id=card class=selected/>");
    }

    #[test]
    fn no_store_and_vary_star_do_not_create_cache_files() {
        let directory = tempfile::tempdir().unwrap();
        let cache = IncrementalDiskCache::open(directory.path(), TtlPolicy::default()).unwrap();
        let no_store = CacheStoreOptions {
            cache_control: Some("no-store".to_owned()),
            ..CacheStoreOptions::default()
        };
        assert_eq!(
            cache.store(&test_key("https://top.example"), &valid_sgbin(), no_store, UNIX_EPOCH).unwrap(),
            CacheStoreResult::Bypassed
        );
        let vary_star = CacheStoreOptions {
            vary: Some("*".to_owned()),
            ..CacheStoreOptions::default()
        };
        assert_eq!(
            cache.store(&test_key("https://top.example"), &valid_sgbin(), vary_star, UNIX_EPOCH).unwrap(),
            CacheStoreResult::Bypassed
        );
        assert!(!directory.path().join(INDEX_FILE).exists());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn fresh_stale_revalidate_and_lru_eviction_follow_policy() {
        let directory = tempfile::tempdir().unwrap();
        let mut policy = TtlPolicy::default();
        let blob_size = valid_sgbin().len() as u64;
        policy.max_disk_bytes = blob_size.saturating_mul(3) / 2;
        let cache = IncrementalDiskCache::open(directory.path(), policy).unwrap();
        let key_a = test_key("https://a.example");
        let key_b = test_key("https://b.example");
        let options = CacheStoreOptions {
            cache_control: Some("max-age=1, stale-while-revalidate=10".to_owned()),
            ..CacheStoreOptions::default()
        };
        let now = UNIX_EPOCH + Duration::from_secs(100);
        cache.store(&key_a, &valid_sgbin(), options.clone(), now).unwrap();
        assert!(matches!(cache.lookup(&key_a, CacheRecordKind::Page, now).unwrap(), CacheLookupResult::Fresh(_)));
        assert!(matches!(
            cache.lookup(&key_a, CacheRecordKind::Page, now + Duration::from_secs(2)).unwrap(),
            CacheLookupResult::StaleWhileRevalidate(_)
        ));
        cache.store(&key_b, &valid_sgbin(), options, now).unwrap();
        assert!(matches!(cache.lookup(&key_a, CacheRecordKind::Page, now).unwrap(), CacheLookupResult::Miss));
    }

    #[test]
    fn corrupted_sgbin_is_a_miss_and_304_does_not_replace_blob() {
        let directory = tempfile::tempdir().unwrap();
        let cache = IncrementalDiskCache::open(directory.path(), TtlPolicy::default()).unwrap();
        let key = test_key("https://top.example");
        let now = UNIX_EPOCH + Duration::from_secs(10);
        let options = CacheStoreOptions {
            cache_control: Some("max-age=1, stale-while-revalidate=5".to_owned()),
            etag: Some("\"v1\"".to_owned()),
            ..CacheStoreOptions::default()
        };
        cache.store(&key, &valid_sgbin(), options, now).unwrap();
        let hit = match cache.lookup(&key, CacheRecordKind::Page, now).unwrap() {
            CacheLookupResult::Fresh(hit) => hit,
            _ => panic!("expected cache hit"),
        };
        assert!(cache.revalidate_304(
            &key, CacheRecordKind::Page, Some("max-age=120"), None,
            Some("\"v1\"".to_owned()), None, now + Duration::from_secs(1)
        ).unwrap());
        assert_eq!(fs::metadata(&hit.path).unwrap().len(), hit.size_bytes);
        let mut corrupt = fs::read(&hit.path).unwrap();
        corrupt[0] ^= 1;
        fs::write(&hit.path, corrupt).unwrap();
        assert!(cache.read_verified(&hit).unwrap().is_none());
        assert!(matches!(cache.lookup(&key, CacheRecordKind::Page, now).unwrap(), CacheLookupResult::Miss));
    }

    #[test]
    fn splice_rebuilds_canonical_blob_and_remaps_signal_and_node_refs() {
        let mut shell = ResolvedDocument::new();
        let mut target = SceneNode::new(20, NodeKind::Box);
        target.children.push(2);
        shell.nodes.push(target);
        shell.nodes[0].children.push(1);
        shell.nodes.push(SceneNode::new(21, NodeKind::Text));
        shell.nodes[1].set_property(Property::new("target", PropertyValue::NodeRef(2)));
        shell.check().unwrap();

        let mut fragment = ResolvedDocument::new();
        let mut replacement = SceneNode::new(20, NodeKind::Box);
        replacement.children.push(2);
        fragment.nodes.push(replacement);
        fragment.nodes[0].children.push(1);
        fragment.nodes.push(SceneNode::new(22, NodeKind::Text));
        fragment.nodes[1].set_property(Property::new("target", PropertyValue::NodeRef(2)));
        fragment.check().unwrap();

        let bytes = splice_fragments_to_sgbin(
            &shell,
            &[SubtreeFragment { target_stable_id: 20, document: fragment }],
        ).unwrap();
        SceneGraphView::parse_zero_copy(&bytes).unwrap();
    }

    #[test]
    fn stylesheet_cache_reuses_the_parsed_index_for_identical_css_bytes() {
        let cache = StylesheetCache::default();
        let css = b"main{display:flex}";
        let first = cache
            .get_or_insert_with(css, || {
                let mut index = StylesheetIndex::default();
                index.insert("/style.css", "main{display:flex}");
                index
            })
            .unwrap();
        let second = cache
            .get_or_insert_with(css, || panic!("identical CSS must reuse the parsed index"))
            .unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(second.get("/style.css"), Some("main{display:flex}"));
        assert!(cache.get(b"main{display:grid}").unwrap().is_none());
    }

    #[test]
    fn startup_recovery_removes_temporary_and_unindexed_orphan_files() {
        let directory = tempfile::tempdir().unwrap();
        {
            let _cache = IncrementalDiskCache::open(directory.path(), TtlPolicy::default()).unwrap();
        }

        let pages = directory.path().join(PAGE_DIR);
        let stylesheets = directory.path().join(STYLESHEET_DIR);
        fs::create_dir_all(&pages).unwrap();
        fs::create_dir_all(&stylesheets).unwrap();
        let orphan_page = pages.join("orphan.sgbin");
        let temporary_page = pages.join(".interrupted-write.tmp");
        let orphan_css = stylesheets.join("orphan.css");
        fs::write(&orphan_page, b"partial-page").unwrap();
        fs::write(&temporary_page, b"partial-temp").unwrap();
        fs::write(&orphan_css, b"orphan-css").unwrap();

        let _recovered =
            IncrementalDiskCache::open(directory.path(), TtlPolicy::default()).unwrap();
        assert!(!orphan_page.exists());
        assert!(!temporary_page.exists());
        assert!(!orphan_css.exists());
    }

    #[test]
    fn replacing_a_page_garbage_collects_unreferenced_stylesheet_and_subtree_files() {
        let directory = tempfile::tempdir().unwrap();
        let cache = IncrementalDiskCache::open(directory.path(), TtlPolicy::default()).unwrap();
        let key = test_key("https://gc.example");
        let old_css = b"body{color:red}".to_vec();
        let old_subtree = b"<article>old</article>".to_vec();
        let old_css_path = cache.stylesheet_path(&hex(blake3::hash(&old_css).as_bytes()));
        let old_subtree_path = cache.subtree_path(&hex(blake3::hash(&old_subtree).as_bytes()));
        let new_css = b"body{color:blue}".to_vec();
        let new_subtree = b"<article>new</article>".to_vec();

        let now = UNIX_EPOCH + Duration::from_secs(500);
        cache.store(
            &key,
            &valid_sgbin(),
            CacheStoreOptions {
                artifacts: CacheArtifacts {
                    stylesheets: vec![old_css],
                    subtrees: vec![old_subtree],
                },
                ..CacheStoreOptions::default()
            },
            now,
        ).unwrap();
        assert!(old_css_path.exists());
        assert!(old_subtree_path.exists());

        cache.commit_incremental_update(
            &key,
            &valid_sgbin(),
            CacheStoreOptions {
                artifacts: CacheArtifacts {
                    stylesheets: vec![new_css],
                    subtrees: vec![new_subtree],
                },
                ..CacheStoreOptions::default()
            },
            now + Duration::from_secs(1),
        ).unwrap();
        assert!(!old_css_path.exists());
        assert!(!old_subtree_path.exists());
    }

}
