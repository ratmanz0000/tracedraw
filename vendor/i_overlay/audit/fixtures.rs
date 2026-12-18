use i_overlay::{
    core::{fill_rule::FillRule::*, overlay::*, overlay_rule::OverlayRule::*},
    i_float::int::point::IntPoint,
};
type Pt = IntPoint<i32>;
fn winding(r: &[Pt], x: i64, y: i64) -> i32 {
    let mut w = 0;
    for (p, q) in r.iter().zip(r.iter().cycle().skip(1)) {
        let [a, b, c, d] = [p.x, p.y, q.x, q.y].map(|v| v as i64 * 10000);
        let side = (c - a) * (y - b) - (d - b) * (x - a);
        if b <= y && y < d && side > 0 {
            w += 1
        }
        if d <= y && y < b && side < 0 {
            w -= 1
        }
    }
    w
}
pub fn audit() {
    println!("owner,scale,operation,disagreements");
    for owner in [false, true] {
        for scale in [1, 10000] {
            let path = |v: &[[i32; 2]]| {
                v.iter()
                    .map(|[x, y]| Pt::new(*x * scale, *y * scale))
                    .collect::<Vec<_>>()
            };
            let a = if owner {
                vec![
                    path(&[[-4, 3], [-7, 6], [-4, 6]]),
                    path(&[[-4, 2], [-1, 5], [-4, 5]]),
                    path(&[[-3, 2], [-10, 5], [-6, 5]]),
                    path(&[[-3, 0], [-4, 1], [-1, 0]]),
                    path(&[[-3, 2], [-3, 5], [-2, 5]]),
                    path(&[[-4, 2], [-4, 4], [0, 4]]),
                    path(&[[-2, 1], [-5, 1], [-2, 4]]),
                ]
            } else {
                vec![path(&[[1, -1], [-2, 0], [1, 0], [1, 5], [0, -2]])]
            };
            let b = if owner {
                vec![]
            } else {
                vec![path(&[[2, -3], [2, 5], [-1, -2], [-1, -3]])]
            };
            for op in [
                Subject,
                Clip,
                Difference,
                InverseDifference,
                Intersect,
                Union,
                Xor,
            ] {
                if owner && op != Union {
                    continue;
                }
                let mut ov = Overlay::from_subj_and_clip(&a, &b);
                ov.options.output_direction = ContourDirection::Clockwise;
                let out = ov.overlay(op, NonZero);
                let mut count = 0;
                {
                    for ix in -1000..200 {
                        for iy in -300..600 {
                            let x = (ix * 100 + 37) * i64::from(scale);
                            let y = (iy * 100 + 53) * i64::from(scale);
                            let s = a.iter().map(|r| winding(r, x, y)).sum::<i32>() != 0;
                            let t = b.iter().map(|r| winding(r, x, y)).sum::<i32>() != 0;
                            let exp = match op {
                                Subject => s,
                                Clip => t,
                                Difference => s && !t,
                                InverseDifference => t && !s,
                                Intersect => s && t,
                                Union => s || t,
                                Xor => s != t,
                            };
                            let got = out.iter().flatten().map(|r| winding(r, x, y)).sum::<i32>() != 0;
                            count += i32::from(exp != got);
                        }
                    }
                }
                println!("{owner},{scale},{op:?},{count}");
            }
        }
    }
}
