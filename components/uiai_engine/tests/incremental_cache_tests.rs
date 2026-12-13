/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::fs;
use std::time::{Duration, UNIX_EPOCH};

use uiai_engine::incremental_disk_cache::{
    CacheArtifacts, CacheLookupResult, CacheRecordKind, CacheStoreOptions, CacheStoreResult,
    IncrementalDiskCache, PartitionKeyInput, PartitionedCacheKey, TtlPolicy,
    CONVERTER_VERSION, scan_semantic_chunks,
};
use uiai_engine::{
    compute_layout_hybrid, rebuild_legacy_id_map, splice_with_shell, Constraints, HybridScene,
    NodeKind, Property, PropertyValue, ResolvedDocument, SceneGraphView, SceneNode,
    SubtreeFragment,
};

fn key(top_level_site: &str) -> PartitionedCacheKey {
    PartitionedCacheKey::new(&PartitionKeyInput {
        converter_version: CONVERTER_VERSION.to_owned(),
        top_level_site: top_level_site.to_owned(),
        frame_origin: "https://app.example.test".to_owned(),
        is_cross_site: false,
        dpr_milli: 1000,
        color_scheme: "light".to_owned(),
        vary_digest: [0x5a; 32],
        normalized_url: "https://app.example.test/dashboard".to_owned(),
    })
}

fn sgbin() -> Vec<u8> {
    let mut document = ResolvedDocument::new();
    document.nodes[0].set_property(Property::new(
        "title",
        PropertyValue::String("incremental cache fixture".to_owned()),
    ));
    document.write_sgbin().unwrap()
}


fn article_document(updated_article: Option<usize>) -> ResolvedDocument {
    let mut document = ResolvedDocument::new();
    document.nodes[0].set_property(Property::new("width", PropertyValue::F32(900.0)));
    for index in 0..20 {
        let article_index = document.nodes.len();
        let text_index = article_index + 1;
        let mut article = SceneNode::new(1_000 + index as u32, NodeKind::Box);
        article.children.push(text_index);
        article.set_property(Property::new(
            "attr.id",
            PropertyValue::String(format!("article-{index}")),
        ));
        article.set_property(Property::new(
            "attr.name",
            PropertyValue::String(if index % 2 == 0 { "story" } else { "feature" }.to_owned()),
        ));
        article.set_property(Property::new(
            "attr.data-uiai-ref",
            PropertyValue::String(format!("ref-{index}")),
        ));
        article.set_property(Property::new("width", PropertyValue::F32(240.0)));
        article.set_property(Property::new("height", PropertyValue::F32(80.0)));

        let mut text = SceneNode::new(2_000 + index as u32, NodeKind::Text);
        let value = if updated_article == Some(index) {
            format!("updated article {index}")
        } else {
            format!("original article {index}")
        };
        text.set_property(Property::new("text", PropertyValue::String(value)));
        text.set_property(Property::new("height", PropertyValue::F32(20.0)));

        document.nodes[0].children.push(article_index);
        document.nodes.push(article);
        document.nodes.push(text);
    }
    document.check().unwrap();
    document
}

fn article_fragment(index: usize) -> ResolvedDocument {
    let mut document = ResolvedDocument::new();
    let mut article = SceneNode::new(1_000 + index as u32, NodeKind::Box);
    article.children.push(2);
    article.set_property(Property::new(
        "attr.id",
        PropertyValue::String(format!("article-{index}")),
    ));
    article.set_property(Property::new(
        "attr.name",
        PropertyValue::String(if index % 2 == 0 { "story" } else { "feature" }.to_owned()),
    ));
    article.set_property(Property::new(
        "attr.data-uiai-ref",
        PropertyValue::String(format!("ref-{index}")),
    ));
    article.set_property(Property::new("width", PropertyValue::F32(240.0)));
    article.set_property(Property::new("height", PropertyValue::F32(80.0)));
    let mut text = SceneNode::new(2_000 + index as u32, NodeKind::Text);
    text.set_property(Property::new(
        "text",
        PropertyValue::String(format!("updated article {index}")),
    ));
    text.set_property(Property::new("height", PropertyValue::F32(20.0)));
    document.nodes[0].children.push(1);
    document.nodes.push(article);
    document.nodes.push(text);
    document.check().unwrap();
    document
}

fn layout_snapshot(document: &ResolvedDocument) -> uiai_engine::HybridLayoutResult {
    let bytes = document.write_sgbin().unwrap();
    let base = SceneGraphView::parse_owned(bytes).unwrap();
    let scene = HybridScene::new(base);
    compute_layout_hybrid(&scene, Constraints::unbounded())
}

fn compare_layouts(
    incremental: &uiai_engine::HybridLayoutResult,
    cold: &uiai_engine::HybridLayoutResult,
) {
    assert_eq!(incremental.boxes, cold.boxes);
    assert_eq!(incremental.stable_node_ids, cold.stable_node_ids);
    assert_eq!(incremental.parent_indices, cold.parent_indices);
    assert_eq!(incremental.z_values, cold.z_values);
    assert_eq!(incremental.clip_flags, cold.clip_flags);
    assert_eq!(incremental.visible, cold.visible);
    assert_eq!(incremental.kinds, cold.kinds);
    assert_eq!(incremental.properties, cold.properties);
    assert_eq!(incremental.nodes_visited, cold.nodes_visited);
    assert_eq!(incremental.constraints_pass_nodes, cold.constraints_pass_nodes);
    assert_eq!(incremental.sizes_pass_nodes, cold.sizes_pass_nodes);
    assert!(incremental.error.is_none());
    assert!(cold.error.is_none());
}

fn compare_legacy_maps(incremental: &ResolvedDocument, cold: &ResolvedDocument) {
    let (incremental_map, incremental_interner) =
        rebuild_legacy_id_map(incremental).unwrap();
    let (cold_map, cold_interner) = rebuild_legacy_id_map(cold).unwrap();

    let mut incremental_ids: Vec<_> = incremental_map
        .id_entries()
        .map(|(handle, node)| (incremental_interner.string(handle).unwrap().to_owned(), node))
        .collect();
    let mut cold_ids: Vec<_> = cold_map
        .id_entries()
        .map(|(handle, node)| (cold_interner.string(handle).unwrap().to_owned(), node))
        .collect();
    incremental_ids.sort();
    cold_ids.sort();
    assert_eq!(incremental_ids, cold_ids);

    let mut incremental_refs: Vec<_> = incremental_map
        .data_ref_entries()
        .map(|(handle, node)| (incremental_interner.string(handle).unwrap().to_owned(), node))
        .collect();
    let mut cold_refs: Vec<_> = cold_map
        .data_ref_entries()
        .map(|(handle, node)| (cold_interner.string(handle).unwrap().to_owned(), node))
        .collect();
    incremental_refs.sort();
    cold_refs.sort();
    assert_eq!(incremental_refs, cold_refs);

    let mut incremental_names: Vec<_> = incremental_map
        .name_entries()
        .map(|(handle, nodes)| {
            (
                incremental_interner.string(handle).unwrap().to_owned(),
                nodes.to_vec(),
            )
        })
        .collect();
    let mut cold_names: Vec<_> = cold_map
        .name_entries()
        .map(|(handle, nodes)| (cold_interner.string(handle).unwrap().to_owned(), nodes.to_vec()))
        .collect();
    incremental_names.sort();
    cold_names.sort();
    assert_eq!(incremental_names, cold_names);

    for stable_id in std::iter::once(1).chain(1_000..1_020).chain(2_000..2_020) {
        assert_eq!(
            incremental_map.by_stable_id(stable_id),
            cold_map.by_stable_id(stable_id)
        );
    }
}

fn default_options() -> CacheStoreOptions {
    CacheStoreOptions {
        cache_control: Some("max-age=2, stale-while-revalidate=30".to_owned()),
        ..CacheStoreOptions::default()
    }
}

#[test]
fn at09_fresh_hit_swr_and_304_keep_the_same_immutable_blob() {
    let directory = tempfile::tempdir().unwrap();
    let cache = IncrementalDiskCache::open(directory.path(), TtlPolicy::default()).unwrap();
    let key = key("https://top-a.example");
    let now = UNIX_EPOCH + Duration::from_secs(10_000);
    let bytes = sgbin();

    cache.store(&key, &bytes, default_options(), now).unwrap();
    let fresh = match cache.lookup(&key, CacheRecordKind::Page, now).unwrap() {
        CacheLookupResult::Fresh(hit) => hit,
        other => panic!("expected Fresh, got {other:?}"),
    };
    assert_eq!(cache.read_verified(&fresh).unwrap().as_deref(), Some(bytes.as_slice()));

    let stale = match cache.lookup(
        &key,
        CacheRecordKind::Page,
        now + Duration::from_secs(3),
    ).unwrap() {
        CacheLookupResult::StaleWhileRevalidate(hit) => hit,
        other => panic!("expected StaleWhileRevalidate, got {other:?}"),
    };
    let before = fs::metadata(&stale.path).unwrap();
    assert!(cache.revalidate_304(
        &key,
        CacheRecordKind::Page,
        Some("max-age=120"),
        None,
        Some("\"fixture-v1\"".to_owned()),
        None,
        now + Duration::from_secs(3),
    ).unwrap());
    let after = fs::metadata(&stale.path).unwrap();
    assert_eq!(before.len(), after.len());
    let refreshed = match cache.lookup(
        &key,
        CacheRecordKind::Page,
        now + Duration::from_secs(4),
    ).unwrap() {
        CacheLookupResult::Fresh(hit) => hit,
        other => panic!("expected revalidated Fresh, got {other:?}"),
    };
    assert_eq!(refreshed.path, stale.path);
    assert_eq!(refreshed.checksum, stale.checksum);
}

#[test]
fn navigation_invalidation_removes_the_old_page_entry() {
    let directory = tempfile::tempdir().unwrap();
    let cache = IncrementalDiskCache::open(directory.path(), TtlPolicy::default()).unwrap();
    let key = key("https://top-a.example");
    let now = UNIX_EPOCH + Duration::from_secs(15_000);
    cache.store(&key, &sgbin(), default_options(), now).unwrap();

    assert!(matches!(
        cache.lookup(&key, CacheRecordKind::Page, now).unwrap(),
        CacheLookupResult::Fresh(_)
    ));
    assert!(cache.remove(&key, CacheRecordKind::Page).unwrap());
    assert!(matches!(
        cache.lookup(&key, CacheRecordKind::Page, now).unwrap(),
        CacheLookupResult::Miss
    ));
    assert!(!cache.remove(&key, CacheRecordKind::Page).unwrap());
}

#[test]
fn at10_one_changed_article_reuses_stylesheet_and_nineteen_chunks() {
    let directory = tempfile::tempdir().unwrap();
    let cache = IncrementalDiskCache::open(directory.path(), TtlPolicy::default()).unwrap();
    let key = key("https://top-a.example");
    let now = UNIX_EPOCH + Duration::from_secs(20_000);
    let old_chunks: Vec<Vec<u8>> = (0..20)
        .map(|index| format!("<article id=\"{index}\">old-{index}</article>").into_bytes())
        .collect();
    let old_options = CacheStoreOptions {
        artifacts: CacheArtifacts {
            stylesheets: vec![b"body{font-family:system-ui}".to_vec()],
            subtrees: old_chunks,
        },
        ..default_options()
    };
    cache.store(&key, &sgbin(), old_options, now).unwrap();

    let mut new_chunks: Vec<Vec<u8>> = (0..20)
        .map(|index| format!("<article id=\"{index}\">old-{index}</article>").into_bytes())
        .collect();
    new_chunks[7] = b"<article id=\"7\">updated</article>".to_vec();
    let new_options = CacheStoreOptions {
        artifacts: CacheArtifacts {
            stylesheets: vec![b"body{font-family:system-ui}".to_vec()],
            subtrees: new_chunks,
        },
        ..default_options()
    };
    let (_, stats) = cache.commit_incremental_update(
        &key,
        &sgbin(),
        new_options,
        now + Duration::from_secs(1),
    ).unwrap();

    assert!(stats.css_reused);
    assert_eq!(stats.reused_chunks, 19);
    assert_eq!(stats.reparsed_chunks, 1);

    // Replacing one of twenty stable article roots must produce the same
    // canonical tree, layout boxes and page-global legacy maps as a cold build.
    let old_document = article_document(None);
    let fragment = article_fragment(7);
    let incremental_document = splice_with_shell(
        &old_document,
        &[SubtreeFragment {
            target_stable_id: 1_007,
            document: fragment,
        }],
    )
    .unwrap();
    let cold_document = article_document(Some(7));
    assert_eq!(incremental_document, cold_document);
    assert_eq!(
        incremental_document.write_sgbin().unwrap(),
        cold_document.write_sgbin().unwrap(),
    );
    compare_layouts(
        &layout_snapshot(&incremental_document),
        &layout_snapshot(&cold_document),
    );
    compare_legacy_maps(&incremental_document, &cold_document);
}

#[test]
fn at11_body_class_changes_ancestor_chain_and_invalidates_article_key() {
    let first = "<body class=\"theme-light\"><main><article id=\"story\">same</article></main></body>";
    let second = "<body class=\"theme-dark\"><main><article id=\"story\">same</article></main></body>";
    let first_chunk = scan_semantic_chunks(first)
        .into_iter()
        .find(|chunk| chunk.tag == "article")
        .unwrap();
    let second_chunk = scan_semantic_chunks(second)
        .into_iter()
        .find(|chunk| chunk.tag == "article")
        .unwrap();

    assert_ne!(
        first_chunk.ancestor_selector_chain,
        second_chunk.ancestor_selector_chain
    );
    let css_hash = [1; 32];
    let inherited_style_hash = [2; 32];
    assert_ne!(
        first_chunk.subtree_key(CONVERTER_VERSION, &css_hash, &inherited_style_hash, first),
        second_chunk.subtree_key(CONVERTER_VERSION, &css_hash, &inherited_style_hash, second)
    );
}

#[test]
fn at12_partition_no_store_corruption_and_lru_are_isolated() {
    let directory = tempfile::tempdir().unwrap();
    let mut policy = TtlPolicy::default();
    let bytes = sgbin();
    policy.max_disk_bytes = (bytes.len() as u64) + 1;
    let cache = IncrementalDiskCache::open(directory.path(), policy).unwrap();
    let first = key("https://top-a.example");
    let second = key("https://top-b.example");
    assert_ne!(first, second);

    let no_store = CacheStoreOptions {
        cache_control: Some("no-store".to_owned()),
        ..CacheStoreOptions::default()
    };
    assert_eq!(
        cache.store(&first, &bytes, no_store, UNIX_EPOCH).unwrap(),
        CacheStoreResult::Bypassed
    );
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);

    cache.store(&first, &bytes, default_options(), UNIX_EPOCH + Duration::from_secs(100)).unwrap();
    let hit = match cache.lookup(
        &first,
        CacheRecordKind::Page,
        UNIX_EPOCH + Duration::from_secs(100),
    ).unwrap() {
        CacheLookupResult::Fresh(hit) => hit,
        other => panic!("expected Fresh, got {other:?}"),
    };
    let mut corrupted = fs::read(&hit.path).unwrap();
    corrupted[0] ^= 0x01;
    fs::write(&hit.path, corrupted).unwrap();
    assert!(cache.read_verified(&hit).unwrap().is_none());
    assert_eq!(
        cache.lookup(&first, CacheRecordKind::Page, UNIX_EPOCH + Duration::from_secs(100)).unwrap(),
        CacheLookupResult::Miss
    );

    cache.store(&first, &bytes, default_options(), UNIX_EPOCH + Duration::from_secs(200)).unwrap();
    cache.store(&second, &bytes, default_options(), UNIX_EPOCH + Duration::from_secs(201)).unwrap();
    assert_eq!(
        cache.lookup(&first, CacheRecordKind::Page, UNIX_EPOCH + Duration::from_secs(201)).unwrap(),
        CacheLookupResult::Miss
    );
}

