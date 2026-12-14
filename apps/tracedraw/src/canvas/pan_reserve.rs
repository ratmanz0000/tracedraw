//! Choose between the large fixed sheet and the existing directional reserve.
//! Only visible layer lengths are inspected. Preparing geometry or visiting
//! individual objects here would put the cost back on every UI frame.

use std::sync::OnceLock;
use tracedraw_core::{Document, PageId};

// Conservative crossover for very large vector pages. The fixed sheet
// reserves up to 768 pixels on each edge. The directional path still keeps
// the visible margin and predicts up to 128 pixels of motion.
const DENSE_PAGE: usize = 65_536;

fn dense(counts: impl Iterator<Item = usize>) -> bool {
    let mut remaining = DENSE_PAGE;
    for count in counts {
        if count >= remaining {
            return true;
        }
        remaining -= count;
    }
    false
}

pub(crate) fn compact(doc: &Document, page: PageId) -> bool {
    let Some((index, page)) = doc.pages.iter().enumerate().find(|(_, p)| p.id == page) else {
        return false;
    };
    let masters = doc
        .master
        .iter()
        .filter(|layer| doc.layer_shows_on(layer, index));
    dense(
        page.layers
            .iter()
            .chain(masters)
            .filter(|layer| layer.visible)
            .map(|layer| layer.shapes.len()),
    )
}

pub(crate) fn use_regions(
    doc: &Document,
    page: PageId,
    enabled: bool,
    strict: bool,
    fixed: bool,
) -> bool {
    static FORCED: OnceLock<bool> = OnceLock::new();
    enabled
        && (!strict
            || fixed
            || *FORCED.get_or_init(|| {
                std::env::var_os("TRACEDRAW_PAN_REGIONS").is_some_and(|v| v == "1")
            })
            || !compact(doc, page))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracedraw_core::geometry::Size;

    #[test]
    fn threshold_includes_multiple_layers_and_stops_early() {
        assert!(!dense([0, DENSE_PAGE - 1].into_iter()));
        assert!(dense([DENSE_PAGE / 2, DENSE_PAGE / 2].into_iter()));
        assert!(dense([1, usize::MAX].into_iter()));
        assert!(dense(
            [DENSE_PAGE]
                .into_iter()
                .chain(std::iter::once_with(|| unreachable!()))
        ));
    }

    #[test]
    fn ordinary_pages_keep_the_configured_strategy() {
        let doc = Document::new("Small", Size::new(1., 1.));
        let id = doc.pages[0].id;
        assert!(!compact(&doc, PageId(u64::MAX)));
        assert!(use_regions(&doc, id, true, true, false));
        assert!(!use_regions(&doc, id, false, true, false));
        assert!(use_regions(&doc, id, true, false, false));
        assert!(use_regions(&doc, id, true, true, true));
    }

    #[test]
    #[ignore = "Requires the four-layer TRACEDRAW_MAP_FIXTURE"]
    fn map_reserve_decision() {
        let bytes = std::fs::read(std::env::var_os("TRACEDRAW_MAP_FIXTURE").unwrap()).unwrap();
        let mut doc = Document::from_tdraw_bytes(&bytes).unwrap();
        drop(bytes);
        let page = doc.pages[0].id;
        assert_eq!(doc.pages[0].layers.len(), 4);
        assert!(compact(&doc, page));
        let forced = std::env::var_os("TRACEDRAW_PAN_REGIONS").is_some_and(|v| v == "1");
        assert_eq!(use_regions(&doc, page, true, true, false), forced);
        assert!(!use_regions(&doc, page, false, true, false));
        assert!(use_regions(&doc, page, true, true, true));
        assert!(use_regions(&doc, page, true, false, false));
        for (i, layer) in doc.pages[0].layers.iter_mut().enumerate() {
            layer.visible = i == 1;
        }
        assert!(compact(&doc, page));
        doc.pages[0].layers[1].visible = false;
        assert!(!compact(&doc, page));
    }
}
