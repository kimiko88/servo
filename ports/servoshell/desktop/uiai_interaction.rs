/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// UIAI interaction state shared by the headed shell toolbar and host callbacks.

use arboard::Clipboard;
use uiai_engine::{FlatTextIndex, HybridLayoutResult, PaintOp, SearchMatch};

#[derive(Default)]
pub(crate) struct UiAiInteraction {
    text_index: Option<FlatTextIndex>,
    matches: Vec<SearchMatch>,
    find_visible: bool,
}

impl UiAiInteraction {
    pub(crate) fn install_layout(&mut self, layout: &HybridLayoutResult) {
        self.text_index = Some(FlatTextIndex::from_layout(layout));
        self.matches.clear();
    }

    pub(crate) fn open_find(&mut self) {
        self.find_visible = true;
    }

    pub(crate) fn close_find(&mut self) {
        self.find_visible = false;
        self.matches.clear();
    }

    pub(crate) fn find_visible(&self) -> bool {
        self.find_visible
    }

    pub(crate) fn search(&mut self, query: &str, case_sensitive: bool) {
        self.matches = self.text_index.as_ref()
            .map(|index| index.find_matches(query, case_sensitive))
            .unwrap_or_default();
    }

    pub(crate) fn match_count(&self) -> usize {
        self.matches.len()
    }

    pub(crate) fn has_selection(&self) -> bool {
        self.text_index.as_ref()
            .and_then(FlatTextIndex::copy_selected_text)
            .is_some()
    }

    pub(crate) fn select_range(
        &mut self,
        start_xy: (f32, f32),
        end_xy: (f32, f32),
    ) -> bool {
        self.text_index.as_mut()
            .and_then(|index| index.select_range(start_xy, end_xy))
            .is_some()
    }

    pub(crate) fn copy_selected_to_clipboard(&self) -> Result<(), String> {
        let selected = self.text_index.as_ref()
            .and_then(FlatTextIndex::copy_selected_text)
            .ok_or_else(|| "No UIAI text selection is active".to_owned())?;
        let mut clipboard = Clipboard::new().map_err(|error| error.to_string())?;
        clipboard.set_text(selected).map_err(|error| error.to_string())
    }

    pub(crate) fn highlight_paint_ops(&self) -> Vec<PaintOp> {
        self.text_index.as_ref()
            .map(|index| index.highlight_paint_ops(&self.matches))
            .unwrap_or_default()
    }

    pub(crate) fn match_bounds(&self) -> Vec<Vec<uiai_engine::TextBounds>> {
        self.matches.iter().map(|found| found.bounds.clone()).collect()
    }
}
