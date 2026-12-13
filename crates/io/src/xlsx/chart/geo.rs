//! Offline country fills. Never send spreadsheet values to a geocoder.
use super::*;

fn coordinate(s: &str, mercator: bool) -> Option<Pos> {
    let (x, y) = s.split_once(',')?;
    let lon = x.parse::<f32>().ok()?;
    let lat = y.parse::<f32>().ok()?.clamp(-85., 85.);
    let y = if mercator {
        lat.to_radians().tan().asinh().to_degrees()
    } else {
        lat
    };
    Some((lon, -y))
}

pub(super) fn map(cv: &mut Canvas, s: &Series, f: Frame) -> Option<()> {
    let geo = s.node.descendants().find(|n| n.has_tag_name("geography"));
    let mercator = geo.and_then(|n| n.attribute("projectionType")) == Some("mercator");
    let world = geo.and_then(|n| n.attribute("viewedRegionType")) == Some("world");
    let mut names = BTreeMap::new();
    for (&i, name) in &s.cat {
        let key = name.trim().to_lowercase();
        let key = match key.as_str() {
            "uk" => "gb",
            "u.s." | "u.s.a." => "us",
            "рф" | "российская федерация" => "ru",
            _ => &key,
        };
        if s.values.contains_key(&i) {
            names.insert(key.to_owned(), i);
        }
    }
    let mut shapes = Vec::new();
    let (mut left, mut top, mut right, mut bottom) = (180f32, 180f32, -180f32, -180f32);
    let mut found = false;
    for line in include_str!("countries.tsv").lines() {
        let mut fields = line.split('\t');
        let id = fields
            .next()?
            .split('|')
            .find_map(|name| names.get(name).copied());
        let label = coordinate(fields.next()?, mercator);
        let mut polygons = Vec::new();
        for ring in fields.next()?.split(';') {
            let pts: Vec<_> = ring
                .split_whitespace()
                .filter_map(|p| coordinate(p, mercator))
                .collect();
            if world || id.is_some() {
                for &(x, y) in &pts {
                    left = left.min(x);
                    right = right.max(x);
                    top = top.min(y);
                    bottom = bottom.max(y);
                }
            }
            polygons.push(pts);
        }
        found |= id.is_some();
        shapes.push((id, label, polygons));
    }
    if !found {
        return None;
    }
    let scale =
        ((f.w() - 20.) / (right - left).max(1.)).min((f.h() - 36.) / (bottom - top).max(1.));
    let project = |(x, y): Pos| {
        (
            f.center().0 + (x - (left + right) * 0.5) * scale,
            f.center().1 - 8. + (y - (top + bottom) * 0.5) * scale,
        )
    };
    let (lo, hi) = s
        .values
        .values()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), &v| {
            (a.min(v), b.max(v))
        });
    let mut mask = tiny_skia::Mask::new(cv.pix.width(), cv.pix.height())?;
    let mut box_path = PathBuilder::new();
    box_path.push_rect(tiny_skia::Rect::from_ltrb(f.l, f.t, f.r, f.b - 16.)?);
    mask.fill_path(
        &box_path.finish()?,
        FillRule::Winding,
        false,
        Transform::identity(),
    );
    for (id, label, polygons) in shapes {
        let mut path = PathBuilder::new();
        for pts in polygons {
            for (j, p) in pts.into_iter().enumerate() {
                let (x, y) = project(p);
                if j == 0 {
                    path.move_to(x, y)
                } else {
                    path.line_to(x, y)
                }
            }
            path.close();
        }
        let Some(path) = path.finish() else { continue };
        let color = id
            .and_then(|i| {
                let v = *s.values.get(&i)?;
                let t = if hi == lo { 1. } else { fraction(v, lo, hi) };
                if let Some(p) = label {
                    let at = project(p);
                    if at.0 >= f.l && at.0 <= f.r && at.1 >= f.t && at.1 <= f.b {
                        s.label(cv, i, v, at, 0.);
                    }
                }
                Some(
                    s.points
                        .get(&i)
                        .copied()
                        .unwrap_or_else(|| tint(s.color, 0.78 * (1. - f64::from(t)))),
                )
            })
            .unwrap_or([228, 231, 235]);
        cv.pix.fill_path(
            &path,
            &paint(color),
            FillRule::EvenOdd,
            Transform::identity(),
            Some(&mask),
        );
        cv.pix.stroke_path(
            &path,
            &paint([255; 3]),
            &Stroke {
                width: 0.75,
                ..Default::default()
            },
            Transform::identity(),
            Some(&mask),
        );
    }
    for j in 0..140 {
        let x = f.center().0.round() - 70. + j as f32;
        cv.rect(
            (x, f.b - 10.),
            (x + 1., f.b - 3.),
            tint(s.color, 0.78 * (1. - j as f64 / 139.)),
        );
    }
    for (x, v) in [(-105., lo), (105., hi)] {
        cv.label(
            s.node,
            &cv.formatted(v, None),
            (f.center().0 + x, f.b - 6.),
            68.,
            10.,
        );
    }
    Some(())
}
