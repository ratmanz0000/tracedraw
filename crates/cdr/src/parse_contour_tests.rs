mod contour_import_regressions {
    use super::*;
    use tracedraw_core::live::Effect;

    const TARGET: u32 = 41;
    const GROUP: u32 = 17;
    const NEIGHBOR: u32 = 55;
    const OUTSIDE: u16 = 0x00c3;
    const INSIDE: u16 = 0x00c7;

    fn color() -> Color {
        Color::rgb8(235, 120, 28)
    }

    fn text_chunk(version: u16, value: &str, framed: bool) -> Vec<u8> {
        if version < 17 {
            return txsm7(version, framed, &[], value);
        }
        let mut out = u32s(&[u32::from(framed)]);
        out.extend([0; 32]); // Reserved text header.
        out.extend(u16s(&[1800]));
        out.extend([0; 3]);
        out.extend(u32s(&[1, 1])); // One frame, id 1.
        out.extend([0; 60]); // Frame transform, path flag and reserved data.
        if !framed {
            out.extend([0; 16]);
            out.extend(u32s(&[0])); // Empty frame settings string.
        }
        out.extend(u32s(&[1, 0])); // One paragraph, style id 0.
        out.push(0);
        if framed {
            out.push(0); // This paragraph has no extra transform.
        }
        out.extend(style_string(version, r#"{"character":{"size":12}}"#));
        out.extend(u32s(&[0, value.len() as u32])); // No extra styles, ASCII characters.
        for _ in value.bytes() {
            out.extend([0, 0, 0xfe, 0, 0, 0, 0, 0]);
        }
        out.extend(u32s(&[value.len() as u32]));
        out.extend(value.as_bytes());
        out.push(0);
        out
    }

    fn text(version: u16, number: u32, value: &str, framed: bool) -> Vec<u8> {
        let (kind, coords) = if framed {
            (OBJ_PARAGRAPH_TEXT, i32s(&[0, 250_000, 150_000]))
        } else {
            (OBJ_ARTISTIC_TEXT, i32s(&[0, 0]))
        };
        list(
            b"obj ",
            &[
                chunk(b"spnd", &u32s(&[number])),
                chunk(b"loda", &loda(kind, &[(ARG_COORDS, coords)])),
                chunk(b"txsm", &text_chunk(version, value, framed)),
            ]
            .concat(),
        )
    }

    fn square(low: i32, high: i32, fill: u32) -> Vec<u8> {
        rectangle(low, low, high, high, fill)
    }

    fn rectangle(x0: i32, y0: i32, x1: i32, y1: i32, fill: u32) -> Vec<u8> {
        let mut coords = u32s(&[5]);
        coords.extend(i32s(&[x0, y0, x1, y0, x1, y1, x0, y1, x0, y0]));
        coords.extend([0x08, 0x40, 0x40, 0x40, 0x48]);
        list(
            b"obj ",
            &chunk(
                b"loda",
                &loda(
                    OBJ_CURVE,
                    &[(ARG_COORDS, coords), (ARG_FILL, u32s(&[fill]))],
                ),
            ),
        )
    }

    fn contour_group(number: u32, flags: u16, declared: u16, actual: u16, framed: bool) -> Vec<u8> {
        // Argument tables come first so the loda helper's padding does not
        // extend the contour argument from its exact 185-byte length.
        let offset = if flags == INSIDE { 3500 } else { 12000 };
        let mut record = u32s(&[1300, 177, offset]);
        record.extend(u16s(&[declared, flags]));
        record.resize(185, 0);
        let end = 32 + record.len() as u32;
        let mut header = u32s(&[end, 1, 20, 28, OBJ_CONTOUR_GROUP, 32, end, ARG_BLEND_STEPS]);
        header.extend(record);
        let mut objects = chunk(b"spnd", &u32s(&[number]));
        objects.extend(list(b"lgob", &chunk(b"loda", &header)));
        for i in 1..=i32::from(actual) {
            if framed {
                let d = 12_000 * i;
                objects.extend(rectangle(-d, -150_000 - d, 250_000 + d, d, 1));
            } else if flags == INSIDE {
                objects.extend(square(2_000 * i, 20_000 / i, 1));
            } else {
                objects.extend(square(-12_000 * i, 250_000 + 12_000 * i, 1));
            }
        }
        list(b"lnkg", &objects)
    }

    fn drawing(
        version: u16,
        flags: u16,
        declared: u16,
        actual: u16,
        owner: Option<u32>,
        forward: bool,
        framed: bool,
    ) -> Document {
        let form = match version {
            15 => b"CDRF",
            17 => b"CDRH",
            19 => b"CDRK",
            23 => b"CDRO",
            24 => b"CDRQ",
            _ => panic!("unknown fixture version"),
        };
        let mut body = chunk(b"mcfg", &mcfg(version, 2_100_000, 2_970_000));
        body.extend(chunk(b"fild", &solid_fild_v13(1, (235, 120, 28))));
        if let Some(owner) = owner {
            let mut links = u32s(&[52, 1, 12, 20, 52, 0x80, GROUP, owner]);
            links.resize(52, 0);
            body.extend(chunk(b"lnkt", &links));
        }
        let named = text(version, TARGET, "Target", framed);
        let cached = contour_group(GROUP, flags, declared, actual, framed);
        let (first, second) = if forward {
            (cached, named)
        } else {
            (named, cached)
        };
        let layer = [
            text(version, NEIGHBOR, "Neighbor", false),
            first,
            second,
            square(550_000, 600_000, 1),
        ]
        .concat();
        body.extend(list(b"page", &list(b"layr", &layer)));
        parse(&riff(form, &body), version).0
    }

    fn find_text<'a>(shapes: &'a [Shape], value: &str) -> &'a Shape {
        shapes
            .iter()
            .find(|shape| {
                matches!(&shape.kind, ShapeKind::Text { spans, .. }
                    if spans.iter().map(|span| span.text.as_str()).collect::<String>() == value)
            })
            .expect("editable text")
    }

    fn paths(shapes: &[Shape]) -> usize {
        shapes
            .iter()
            .filter(|shape| matches!(&shape.kind, ShapeKind::Path { .. }))
            .count()
    }

    #[test]
    fn linked_text_contours_open_as_effects_across_versions() {
        for version in [15, 17, 19, 23, 24] {
            let doc = drawing(version, OUTSIDE, 3, 3, Some(TARGET), false, false);
            let shapes = &doc.pages[0].layers[0].shapes;
            assert_eq!(shapes.len(), 3, "version {version}");
            assert_eq!(paths(shapes), 1, "the unrelated curve stays");
            assert!(find_text(shapes, "Neighbor").effects.is_empty());
            assert!(
                matches!(
                    find_text(shapes, "Target").effects.as_slice(),
                    [Effect::Contour { outside: true, steps: 3, offset, fill_to, .. }]
                        if (*offset - 1.2).abs() < 1e-9 && fill_to.to_rgb8() == color().to_rgb8()
                ),
                "version {version}: {:?}",
                find_text(shapes, "Target").effects
            );
        }
    }

    #[test]
    fn linked_inside_contour_can_name_text_after_its_cache() {
        let doc = drawing(24, INSIDE, 1, 1, Some(TARGET), true, false);
        let shapes = &doc.pages[0].layers[0].shapes;
        assert_eq!(shapes.len(), 3);
        assert_eq!(paths(shapes), 1);
        assert!(find_text(shapes, "Neighbor").effects.is_empty());
        assert!(matches!(
            find_text(shapes, "Target").effects.as_slice(),
            [Effect::Contour { outside: false, steps: 1, offset, fill_to, .. }]
                if (*offset - 0.35).abs() < 1e-9 && fill_to.to_rgb8() == color().to_rgb8()
        ));
    }

    #[test]
    fn multiple_contours_keep_their_owners_and_the_curves_between_them() {
        let version = 24;
        let inner_group = 34;
        let mut body = chunk(b"mcfg", &mcfg(version, 2_100_000, 2_970_000));
        body.extend(chunk(b"fild", &solid_fild_v13(1, (235, 120, 28))));
        let mut links = u32s(&[88, 2, 12, 24, 56, 88, 0x80, GROUP, TARGET]);
        links.resize(56, 0);
        links.extend(u32s(&[0x80, inner_group, NEIGHBOR]));
        links.resize(88, 0);
        body.extend(chunk(b"lnkt", &links));

        let layer = [
            text(version, TARGET, "Target", false),
            contour_group(GROUP, OUTSIDE, 3, 3, false),
            square(550_000, 600_000, 1),
            contour_group(inner_group, INSIDE, 1, 1, false),
            text(version, NEIGHBOR, "Neighbor", false),
        ]
        .concat();
        body.extend(list(b"page", &list(b"layr", &layer)));
        let (doc, _) = parse(&riff(b"CDRQ", &body), version);
        let shapes = &doc.pages[0].layers[0].shapes;
        assert_eq!(shapes.len(), 3);
        assert!(matches!(shapes[1].kind, ShapeKind::Path { .. }));
        assert!(matches!(
            find_text(shapes, "Target").effects.as_slice(),
            [Effect::Contour {
                outside: true,
                steps: 3,
                ..
            }]
        ));
        assert!(matches!(
            find_text(shapes, "Neighbor").effects.as_slice(),
            [Effect::Contour {
                outside: false,
                steps: 1,
                ..
            }]
        ));
    }

    #[test]
    fn paragraph_frame_contour_keeps_its_rectangular_appearance() {
        let doc = drawing(24, OUTSIDE, 1, 1, Some(TARGET), false, true);
        let shapes = &doc.pages[0].layers[0].shapes;
        assert_eq!(shapes.len(), 4);
        assert_eq!(paths(shapes), 2);
        let text = find_text(shapes, "Target");
        assert!(matches!(text.kind, ShapeKind::Text { frame: Some(_), .. }));
        assert!(text.effects.is_empty(), "a frame is not a glyph outline");
    }

    #[test]
    fn incomplete_or_unrecognized_contour_links_keep_their_curves() {
        for (flags, declared, owner) in [
            (OUTSIDE, 1, None),         // Detached appearance.
            (OUTSIDE, 1, Some(999)),    // Explicit target does not exist.
            (OUTSIDE, 3, Some(TARGET)), // Cache is missing two steps.
            (OUTSIDE, 0, Some(TARGET)), // No actual effect is declared.
            (0x00f3, 1, Some(TARGET)),  // Unknown placement flags.
        ] {
            let doc = drawing(24, flags, declared, 1, owner, false, false);
            let shapes = &doc.pages[0].layers[0].shapes;
            assert_eq!(shapes.len(), 4, "{flags:#x}, {declared}, {owner:?}");
            assert_eq!(paths(shapes), 2);
            assert!(find_text(shapes, "Target").effects.is_empty());
            assert!(find_text(shapes, "Neighbor").effects.is_empty());
        }
    }

    #[test]
    fn a_contour_with_unrecognised_paint_order_keeps_its_curve() {
        let doc = drawing(24, OUTSIDE, 1, 1, Some(TARGET), true, false);
        let shapes = &doc.pages[0].layers[0].shapes;
        assert_eq!(paths(shapes), 2);
        assert!(find_text(shapes, "Target").effects.is_empty());
    }
}
