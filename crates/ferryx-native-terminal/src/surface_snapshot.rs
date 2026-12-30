use std::sync::Arc;

use super::composition::SurfaceCompositionLayout;
use super::renderer::canonical_scenario;
use super::snapshot::{CellSnapshot, CellText, CellWide, RenderSnapshot};

pub fn snapshot_for_layout(
    layout: SurfaceCompositionLayout,
) -> (RenderSnapshot, super::renderer::SelectionSnapshot) {
    let (mut snapshot, selection) = canonical_scenario();
    let empty_cell = CellSnapshot {
        text: CellText::default(),
        wide: CellWide::Narrow,
        fg: None,
        bg: None,
        fg_ident: None,
        underline_ident: None,
        bold: false,
        italic: false,
        underline: false,
        inverse: false,
        faint: false,
        blink: false,
        invisible: false,
        strikethrough: false,
        overline: false,
    };
    let cols = layout.cols as usize;
    let rows = layout.rows as usize;
    snapshot
        .grid
        .resize_with(rows, || Arc::new(vec![empty_cell.clone(); cols]));
    for row in &mut snapshot.grid {
        if row.len() != cols {
            Arc::make_mut(row).resize(cols, empty_cell.clone());
        }
    }
    snapshot.cols = layout.cols;
    snapshot.rows = layout.rows;
    (snapshot, selection)
}
