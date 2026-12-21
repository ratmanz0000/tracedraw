//! Recycle small path storage only. Device coordinates and coverage are
//! recomputed for every camera, including fractional zoom and pan.
use super::{BezPath, PathBuilder, PathEl, Point, Rect, ShapeKind, SkPath};
use std::cell::{Cell, RefCell};

const LIMIT: usize = 64;
type Template = ((u32, u64, u64), BezPath);

thread_local! {
    static UNITS: RefCell<Vec<Template>> = const { RefCell::new(Vec::new()) };
    static POLYGON: Cell<Option<BezPath>> = const { Cell::new(None) };
    static BUILDER: Cell<Option<PathBuilder>> = const { Cell::new(None) };
}

/// The model's unbent polygon is a unit polygon stretched to a rectangle.
/// Cache only its unit vertices, never a rounded or translated screen path.
pub(super) fn polygon(kind: &ShapeKind) -> Option<BezPath> {
    let ShapeKind::Polygon {
        rect,
        points,
        sharpness,
        complex: None,
        twist,
        bend,
    } = kind
    else {
        return None;
    };
    if *bend != 0.0 || *points > 30 || !sharpness.is_finite() || !twist.is_finite() {
        return None;
    }
    let key = (*points, sharpness.to_bits(), twist.to_bits());
    let centre = rect.center();
    let (rx, ry) = (rect.width() / 2.0, rect.height() / 2.0);
    let map = |p: Point| Point::new(centre.x + rx * p.x, centre.y + ry * p.y);
    UNITS.with(|units| {
        let mut units = units.borrow_mut();
        let index = units
            .iter()
            .position(|(k, _)| *k == key)
            .unwrap_or_else(|| {
                if units.len() >= 4 {
                    units.remove(0);
                }
                let unit = tracedraw_core::geometry::twisted_polygon_path(
                    Rect::new(-1., -1., 1., 1.),
                    *points,
                    *sharpness,
                    *twist,
                );
                units.push((key, unit));
                units.len() - 1
            });
        let elements = units.get(index)?.1.elements();
        let mut path = POLYGON
            .take()
            .unwrap_or_else(|| BezPath::with_capacity(LIMIT));
        path.truncate(0);
        for element in elements {
            match *element {
                PathEl::MoveTo(p) => path.move_to(map(p)),
                PathEl::LineTo(p) => path.line_to(map(p)),
                PathEl::ClosePath => path.close_path(),
                _ => {
                    recycle_polygon(path);
                    return None;
                }
            }
        }
        Some(path)
    })
}

pub(super) fn recycle_polygon(path: BezPath) {
    if path.elements().len() <= LIMIT {
        POLYGON.set(Some(path));
    }
}

pub(super) fn builder(len: usize) -> PathBuilder {
    if len <= LIMIT {
        if let Some(builder) = BUILDER.take() {
            return builder;
        }
    }
    PathBuilder::with_capacity(len, len * 3)
}

pub(super) fn recycle(path: SkPath) {
    if path.verbs().len() <= LIMIT && path.points().len() <= LIMIT * 3 {
        BUILDER.set(Some(path.clear()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Affine, Shape, ShapeId, to_sk_path, to_sk_path_in};

    #[test]
    fn cached_vertices_preserve_model_and_device_coordinates() {
        for zoom in [0.34416667, 0.39579165, 2.35, 0.34416667] {
            for (points, sharpness, twist) in [(5, 0., 0.), (6, 0.44, 0.), (13, 0.6, -0.1)] {
                let shape = Shape::new(
                    ShapeId(1),
                    ShapeKind::Polygon {
                        rect: Rect::new(-3.625, 1.7, 0.157, 2.33),
                        points,
                        sharpness,
                        twist,
                        complex: None,
                        bend: 0.,
                    },
                );
                let path = polygon(&shape.kind).unwrap();
                let expected = shape.local_path();
                assert_eq!(path, expected);
                let view = Affine::new([zoom, 0., 0., -zoom, 50.25, 42.625]);
                let actual = to_sk_path_in(view, &path).unwrap();
                let reference = to_sk_path(&(view * &expected)).unwrap();
                assert_eq!(actual.verbs(), reference.verbs());
                assert_eq!(actual.points(), reference.points());
                recycle(actual);
                recycle_polygon(path);
            }
        }
    }
}
