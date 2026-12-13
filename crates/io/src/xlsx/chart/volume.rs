//! Project worksheet chart faces into the preview's plot rectangle.
use super::*;
type Vertex = (f32, f32, f32);
struct Camera {
    yaw: f32,
    pitch: f32,
    perspective: f32,
    depth: f32,
    frame: Frame,
}
impl Camera {
    fn new(chart: Node, frame: Frame, pie: bool) -> Self {
        let view = child(chart, "view3D");
        let setting = |key: &str, default: f64, low: f64, high: f64| {
            view.and_then(|v| val(v, key))
                .and_then(number)
                .unwrap_or(default)
                .clamp(low, high) as f32
        };
        Self {
            yaw: setting("rotY", if pie { 0. } else { 20. }, 0., 360.).to_radians(),
            pitch: setting("rotX", if pie { 40. } else { 15. }, -90., 90.).to_radians(),
            perspective: if view.is_some_and(|v| yes(v, "rAngAx")) {
                0.
            } else {
                setting("perspective", 30., 0., 240.) / 720.
            },
            depth: if pie {
                1.
            } else {
                setting("depthPercent", 100., 20., 200.) / 200.
            },
            frame,
        }
    }
    fn project(&self, (x, y, z): Vertex) -> (Pos, f32) {
        let (sy, cy) = self.yaw.sin_cos();
        let (sx, cx) = self.pitch.sin_cos();
        let z = z * self.depth;
        let (u, d) = (x * cy + z * sy, z * cy - x * sy);
        let (v, w) = (y * cx + d * sx, d * cx - y * sx);
        let k = 1. / (1. + w * self.perspective);
        let (a, b) = self.frame.center();
        (
            (
                a + u * self.frame.w() * 0.70 * k,
                b - v * self.frame.h() * 0.70 * k,
            ),
            w,
        )
    }
}
fn shade(c: Color, f: f32) -> Color {
    c.map(|v| (v as f32 * f).min(255.) as u8)
}
pub(super) fn draw(cv: &mut Canvas, chart: Node, series: &[Series], f: Frame, count: usize) {
    let Some(first) = series.first() else { return };
    let theme = cv.theme;
    let mut camera = Camera::new(chart, f, first.circular());
    if first.circular() {
        let side = f.h().min(f.w());
        let (x, y) = f.center();
        camera.frame = Frame {
            l: x - side / 2.,
            t: y - side / 2.,
            r: x + side / 2.,
            b: y + side / 2.,
        };
    }
    let mut caps = Vec::new();
    let mut faces = Vec::new();
    let mut face = |corners: &[Vertex], color: Color| {
        let mut depth = 0.;
        let mut pts = Vec::with_capacity(corners.len());
        for &p in corners {
            let (q, z) = camera.project(p);
            depth += z;
            pts.push(q);
        }
        faces.push((depth / corners.len() as f32, pts, color));
    };
    if first.circular() {
        let sum = first.values.values().map(|v| v.abs()).sum::<f64>();
        if sum <= 0. {
            return;
        }
        let mut a = val(first.plot, "firstSliceAng")
            .and_then(number)
            .unwrap_or(0.)
            .rem_euclid(360.) as f32
            * TAU
            / 360.;
        let vertex = |angle: f32, h: f32| (angle.sin() * 0.53, h, angle.cos() * 0.53);
        for (&i, &value) in &first.values {
            let percent = value.abs() / sum;
            let b = a + TAU * percent as f32;
            let color = first.color_at(i, theme);
            let n = ((b - a) * 32.).ceil().max(1.) as usize;
            let mut cap = vec![(0., 0.09, 0.)];
            for j in 0..=n {
                let angle = a + (b - a) * j as f32 / n as f32;
                cap.push(vertex(angle, 0.09));
                if j > 0 {
                    let prev = angle - (b - a) / n as f32;
                    face(
                        &[
                            vertex(prev, -0.09),
                            vertex(angle, -0.09),
                            vertex(angle, 0.09),
                            vertex(prev, 0.09),
                        ],
                        shade(color, 0.65 + 0.17 * angle.sin()),
                    );
                }
            }
            // A sector's top is always in front of the back rim, even
            // when the two faces have similar average depths.
            let top: Vec<_> = cap.into_iter().map(|v| camera.project(v).0).collect();
            caps.push((top, color));
            first.label(
                cv,
                i,
                value,
                {
                    let (u, h, v) = vertex((a + b) / 2., 0.09);
                    camera.project((u * 0.73, h, v * 0.73)).0
                },
                percent,
            );
            a = b;
        }
    } else {
        let (lo, hi) = axis_range(
            series,
            chart.descendants().find(|n| n.has_tag_name("valAx")),
        );
        let y = |v: f64| fraction(v, lo, hi) - 0.5;
        let floor = child(chart, "floor")
            .and_then(|n| theme.fill(n))
            .unwrap_or([235, 235, 235]);
        // The floor and far wall must stay behind every data face.
        let far = if camera.yaw.cos() >= 0. { 0.5 } else { -0.5 };
        let project = |x, y, z| camera.project((x, y, z)).0;
        cv.poly(
            &[
                project(-0.5, -0.5, -far),
                project(0.5, -0.5, -far),
                project(0.5, -0.5, far),
                project(-0.5, -0.5, far),
            ],
            floor,
            0.,
        );
        if let Some(wall) = child(chart, "backWall") {
            if let Some(c) = theme.fill(wall) {
                cv.poly(
                    &[
                        project(-0.5, -0.5, far),
                        project(0.5, -0.5, far),
                        project(0.5, 0.5, far),
                        project(-0.5, 0.5, far),
                    ],
                    c,
                    0.,
                );
            }
        }
        let axis = chart
            .descendants()
            .find(|n| n.has_tag_name("valAx"))
            .unwrap_or(chart);
        let grid = child(axis, "majorGridlines")
            .map(|g| theme.line(g, GRID, 1.))
            .unwrap_or((GRID, 1.));
        if !yes(axis, "delete") {
            for k in 0..=5 {
                let t = k as f32 / 5. - 0.5;
                let v = lo + (hi - lo) * k as f64 / 5.;
                let (a, b, pos) = if first.horizontal() {
                    (
                        project(t, -0.5, far),
                        project(t, 0.5, far),
                        project(t, -0.58, -far),
                    )
                } else {
                    (
                        project(-0.5, t, far),
                        project(0.5, t, far),
                        project(-0.5, t, -far),
                    )
                };
                cv.stroke(&[pos, a, b], grid);
                if val(axis, "tickLblPos") != Some("none") {
                    let at = if first.horizontal() {
                        (pos.0, pos.1 + 8.)
                    } else {
                        (pos.0 - 22., pos.1)
                    };
                    cv.label(
                        axis,
                        &cv.formatted(
                            v,
                            child(axis, "numFmt").and_then(|n| n.attribute("formatCode")),
                        ),
                        at,
                        41.,
                        11.,
                    );
                }
            }
        }
        let layers = series.len() as f32;
        let x = |i: usize| (i as f32 + 0.5) / count as f32 - 0.5;
        let mut stacked = BTreeMap::new();
        for (j, s) in series.iter().enumerate() {
            let z = if s.stacked() {
                0.
            } else {
                (j as f32 + 0.5) / layers - 0.5
            };
            let dz = if s.stacked() { 0.23 } else { 0.32 / layers };
            let dx = 0.34 / count as f32;
            for (&i, &v) in &s.values {
                let base = if s.stacked() {
                    let a = stacked.entry((i, v < 0.)).or_insert(0.);
                    let prev = *a;
                    *a += v;
                    prev
                } else {
                    0.
                };
                let (u, h, b) = (x(i), y(v + base), y(base));
                let c = s.color_at(i, theme);
                let vertex = |x, y, z| if s.horizontal() { (y, x, z) } else { (x, y, z) };
                let p = |x, y, z| vertex(u + x, y, z);
                match s.kind {
                    "surface3DChart" | "surfaceChart" => {
                        if let (Some(&right), Some(next)) =
                            (s.values.get(&(i + 1)), series.get(j + 1))
                        {
                            if let (Some(&below), Some(&diagonal)) =
                                (next.values.get(&i), next.values.get(&(i + 1)))
                            {
                                let far = z + 1. / layers;
                                let color = theme.accent(
                                    (fraction((v + right + below + diagonal) / 4., lo, hi) * 5.)
                                        .round() as usize,
                                );
                                face(
                                    &[
                                        (u, h, z),
                                        (x(i + 1), y(right), z),
                                        (x(i + 1), y(diagonal), far),
                                        (u, y(below), far),
                                    ],
                                    color,
                                );
                            }
                        }
                    }
                    "line3DChart" | "area3DChart" => {
                        if let Some(&next) = s.values.get(&(i + 1)) {
                            let q = x(i + 1);
                            let h2 = y(next);
                            face(
                                &[
                                    (u, h, z - dz),
                                    (q, h2, z - dz),
                                    (q, h2, z + dz),
                                    (u, h, z + dz),
                                ],
                                c,
                            );
                            if s.kind == "area3DChart" {
                                face(
                                    &[
                                        (u, b, z - dz),
                                        (q, b, z - dz),
                                        (q, h2, z - dz),
                                        (u, h, z - dz),
                                    ],
                                    shade(c, 0.85),
                                );
                            }
                        }
                    }
                    _ => {
                        for side in [-1., 1.] {
                            let d = side * dz;
                            let w = side * dx;
                            face(
                                &[
                                    p(-dx, b, z + d),
                                    p(dx, b, z + d),
                                    p(dx, h, z + d),
                                    p(-dx, h, z + d),
                                ],
                                c,
                            );
                            face(
                                &[
                                    p(w, b, z - dz),
                                    p(w, b, z + dz),
                                    p(w, h, z + dz),
                                    p(w, h, z - dz),
                                ],
                                shade(c, 0.72),
                            );
                        }
                        face(
                            &[
                                p(-dx, h, z - dz),
                                p(dx, h, z - dz),
                                p(dx, h, z + dz),
                                p(-dx, h, z + dz),
                            ],
                            tint(c, 0.28),
                        );
                    }
                }
                let at = camera.project(vertex(u, h, z)).0;
                s.label(
                    cv,
                    i,
                    v,
                    if first.horizontal() {
                        (at.0 + 10., at.1)
                    } else {
                        (at.0, at.1 - 8.)
                    },
                    0.,
                );
            }
        }
        for i in (0..count).step_by(count.div_ceil(9)) {
            cv.label(
                first.plot,
                &first.category(i),
                if first.horizontal() {
                    project(-0.59, x(i), -far)
                } else {
                    project(x(i), -0.59, -far)
                },
                54.,
                10.,
            );
        }
    }
    faces.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (_, pts, color) in faces {
        if first.circular() {
            // Cover the antialiasing seam between adjacent rim segments.
            cv.stroke(&pts, (color, 1.15));
        }
        cv.poly(&pts, color, 0.);
        if first.kind == "surface3DChart" {
            cv.stroke(&pts, (shade(color, 0.64), 0.85));
        }
        if first.kind == "line3DChart" {
            cv.stroke(&pts, (color, 1.3));
        }
    }
    for (cap, color) in caps {
        cv.poly(&cap, color, 0.);
    }
}
