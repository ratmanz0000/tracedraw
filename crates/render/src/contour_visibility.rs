//! Conservative page-space rejection before fitting live contour paths.

use super::{disjoint, plain_vector_outline_reach, Fill, Rect, Shape, ShapeKind};
use tracedraw_core::live::Effect;

/// The caller supplies the same device-pixel fringe used for exact casts.
/// Reject only simple convex primitives with a translation and a single
/// bounded contour. Other cases retain the fitted-path visibility check.
pub(super) fn outside(shape: &Shape, expanded_view: Rect) -> bool {
    let [Effect::Contour {
        steps,
        offset,
        to_center: false,
        ..
    }] = shape.effects.as_slice()
    else {
        return false;
    };
    if !(1..=8).contains(steps)
        || !offset.is_finite()
        || !matches!(shape.fill, Fill::None | Fill::Solid(_))
        || !shape.extra_fills.is_empty()
        || !shape.extra_strokes.is_empty()
        || shape.raster_fx.is_some()
        || shape.spline.is_some()
        || shape.common_shape.is_some()
        || shape.scale_grid.is_some()
        || shape.opacity_mask.is_some()
    {
        return false;
    }
    let rect = match &shape.kind {
        ShapeKind::Rect {
            rect,
            radius,
            corners: None,
        } if radius.is_finite() => *rect,
        ShapeKind::Polygon {
            rect,
            points: 3..=32,
            sharpness,
            complex: None,
            twist,
            bend,
        } if *sharpness == 0. && *twist == 0. && *bend == 0. => *rect,
        _ => return false,
    };
    let [a, b, c, d, x, y] = shape.transform.as_coeffs();
    if [a, b, c, d] != [1., 0., 0., 1.]
        || !x.is_finite()
        || !y.is_finite()
        || !rect.is_finite()
        || rect.width() <= 0.
        || rect.height() <= 0.
    {
        return false;
    }
    let Some(outline) = plain_vector_outline_reach(shape.stroke.as_ref()) else {
        return false;
    };
    // The last step bounds every accelerated intermediate offset. The
    // outline backend limits mitres to a minimum angle of pi/100, giving
    // 1/sin(pi/200) < 64. Include an entire expanded diagonal for the
    // contour fitter's curved ends and 1 mm for coordinate rounding.
    let extent = 64. * offset.abs().max(0.001) * f64::from(*steps);
    let diagonal = (rect.width() + 2. * extent).hypot(rect.height() + 2. * extent);
    let pad = extent + diagonal + outline + 1.;
    let body = shape.transform.transform_rect_bbox(rect).inflate(pad, pad);
    if !body.is_finite() || !disjoint(body, expanded_view) {
        return false;
    }
    let Some(shadow) = &shape.shadow else {
        return true;
    };
    if shadow.perspective.is_some() || !shadow.blur.is_finite() {
        return false;
    }
    let spread = 3. * shadow.blur.max(0.);
    let cast = shadow
        .silhouette_transform(body)
        .transform_rect_bbox(body)
        .inflate(spread, spread);
    cast.is_finite() && disjoint(cast, expanded_view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracedraw_core::{Affine, Color, Shadow, ShapeId, Vec2};

    #[test]
    fn never_reject_a_cast_entering_the_view_from_a_distant_contour() {
        let rect = Rect::new(250., 40., 252., 41.);
        let view = Rect::new(-8., -8., 108., 108.);
        for kind in [
            ShapeKind::Rect {
                rect,
                radius: 0.24,
                corners: None,
            },
            ShapeKind::Polygon {
                rect,
                points: 5,
                sharpness: 0.,
                complex: None,
                twist: 0.,
                bend: 0.,
            },
        ] {
            let mut s = Shape::new(ShapeId(7), kind);
            s.fill = Fill::Solid(Color::BLACK);
            s.opacity = 0.78;
            s.effects.push(Effect::Contour {
                steps: 2,
                offset: 0.12,
                outside: true,
                to_center: false,
                both: false,
                fill_to: Color::WHITE,
                outline_to: None,
                fill_end_to: None,
                color_blend: 0,
                corners: Some(tracedraw_core::shaping::Join::Miter),
                accel_objects: 0.,
                accel_colors: 0.,
            });
            s.shadow = Some(Shadow {
                offset: Vec2::new(1., -1.),
                blur: 1.,
                ..Default::default()
            });
            assert!(outside(&s, view));
            s.transform = Affine::translate((-200., 0.));
            assert!(!outside(&s, view));
            s.transform = Affine::rotate(0.2);
            assert!(!outside(&s, view));
            s.transform = Affine::IDENTITY;
            s.shadow = Some(Shadow {
                offset: Vec2::new(-200., 0.),
                ..Default::default()
            });
            assert!(!outside(&s, view));
            s.shadow = Some(Shadow {
                blur: 60.,
                ..Default::default()
            });
            assert!(!outside(&s, view));
        }
    }
}
