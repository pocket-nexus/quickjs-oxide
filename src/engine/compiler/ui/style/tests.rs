use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use super::*;

fn base_map(rec: &StyleRecord) -> BTreeMap<u8, u32> {
    rec.base.iter().map(|p| (p.prop, p.value)).collect()
}

fn variant_map(props: &[StyleProp]) -> BTreeMap<u8, u32> {
    props.iter().map(|p| (p.prop, p.value)).collect()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn hex_decode(hex: &str) -> Vec<u8> {
    let hex = hex.trim();
    assert_eq!(hex.len() % 2, 0, "odd hex length");
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("valid hex"))
        .collect()
}

#[test]
fn palette_opacity_and_arbitrary_colors() {
    assert_eq!(palette_color("white"), Some(abgr(255, 255, 255, 255)));
    assert_eq!(palette_color("black"), Some(abgr(0, 0, 0, 255)));
    assert_eq!(palette_color("transparent"), Some(0));
    assert_eq!(
        palette_color("slate-900"),
        Some(abgr(0x0f, 0x17, 0x2a, 255))
    );
    assert_eq!(
        palette_color("indigo-500"),
        Some(abgr(0x63, 0x66, 0xf1, 255))
    );
    assert_eq!(
        palette_color("emerald-400"),
        Some(abgr(0x34, 0xd3, 0x99, 255))
    );
    assert_eq!(palette_color("rose-950"), Some(abgr(0x4c, 0x05, 0x19, 255)));
    assert_eq!(palette_color("slate-901"), None);
    assert_eq!(palette_color("mauve-500"), None);
    assert_eq!(palette_color("slate"), None);

    // `/opacity` modifiers
    let rec = parse_class_literal("bg-slate-900/50 text-white/10 border-[#112233]/80").unwrap();
    let m = base_map(&rec);
    // 255 * 0.5 = 127.5 -> 128
    assert_eq!(m[&prop::BG_COLOR], abgr(0x0f, 0x17, 0x2a, 128));
    // 255 * 0.1 = 25.5 -> 26
    assert_eq!(m[&prop::TEXT_COLOR], abgr(255, 255, 255, 26));
    // 255 * 0.8 = 204
    assert_eq!(m[&prop::BORDER_COLOR], abgr(0x11, 0x22, 0x33, 204));

    // Arbitrary hex (3, 4, 6, 8) and rgb/rgba
    let rec2 = parse_class_literal(
        "bg-[#123] text-[#ff00aa80] border-[#f0a8] from-[rgb(17,34,51)] to-[rgba(255,0,170,0.5)] via-[rgb(10_20_30_/_20%)]",
    )
    .unwrap();
    let m2 = base_map(&rec2);
    assert_eq!(m2[&prop::BG_COLOR], abgr(0x11, 0x22, 0x33, 255));
    assert_eq!(m2[&prop::TEXT_COLOR], abgr(0xff, 0x00, 0xaa, 0x80));
    assert_eq!(m2[&prop::BORDER_COLOR], abgr(0xff, 0x00, 0xaa, 0x88));
    assert_eq!(m2[&prop::GRAD_FROM], abgr(17, 34, 51, 255));
    assert_eq!(m2[&prop::GRAD_TO], abgr(255, 0, 170, 128));
    assert_eq!(m2[&prop::GRAD_VIA], abgr(10, 20, 30, 51));
}

#[test]
fn font_slots_and_custom_bindings() {
    assert_eq!(DEFAULT_FONT_SLOT, 2);
    assert_eq!(font_slot_for(12, false, false, None, &[]).unwrap(), 0);
    assert_eq!(font_slot_for(16, false, false, None, &[]).unwrap(), 2);
    assert_eq!(font_slot_for(24, true, false, None, &[]).unwrap(), 12);
    assert_eq!(font_slot_for(36, true, false, None, &[]).unwrap(), 13);
    assert_eq!(font_slot_for(54, false, false, None, &[]).unwrap(), 14);
    assert_eq!(font_slot_for(54, true, false, None, &[]).unwrap(), 15);
    assert_eq!(font_slot_for(12, false, true, None, &[]).unwrap(), 16);
    assert_eq!(font_slot_for(16, true, true, None, &[]).unwrap(), 18); // mono ignores bold
    assert_eq!(font_slot_for(10, false, false, None, &[]).unwrap(), 19);
    assert_eq!(font_slot_for(10, true, false, None, &[]).unwrap(), 20);

    assert_eq!(
        font_slot_info(20, &[]).unwrap(),
        FontSlotInfo {
            px: 10,
            bold: true,
            mono: false,
            face: "bold".to_owned(),
            line_height: None,
        }
    );

    let theme = ThemeConfig::new()
        .with_font_slot(AppFontSlotBinding {
            slot: 24,
            px: 13,
            face: "regular".to_owned(),
            line_height: None,
        })
        .with_font_slot(AppFontSlotBinding {
            slot: 25,
            px: 18,
            face: "display".to_owned(),
            line_height: Some(22),
        });
    let mut compiler = StyleCompiler::with_theme(theme).unwrap();
    let r1 = compiler.parse_class_literal("text-[13px]").unwrap();
    assert_eq!(base_map(&r1)[&prop::FONT_SLOT], 24);
    let r2 = compiler
        .parse_class_literal("text-lg font-display")
        .unwrap();
    assert_eq!(base_map(&r2)[&prop::FONT_SLOT], 25);

    // Unbound custom px produces PUI503
    let err = compiler.parse_class_literal("text-[15px]").unwrap_err();
    assert_eq!(err[0].code, StyleDiagnosticCode::Pui503);
    assert!(err[0].message.contains("15px"));
}

#[test]
fn layout_box_visual_text_and_transform_utilities() {
    // Flex & spacing
    let flex = parse_class_literal(
        "flex flex-col flex-wrap justify-between items-center gap-3 p-2 px-4 mt-1.5 -ml-2",
    )
    .unwrap();
    let fm = base_map(&flex);
    assert_eq!(fm[&prop::DISPLAY], Display::Flex as u32);
    assert_eq!(fm[&prop::FLEX_DIR], FlexDir::Col as u32);
    assert_eq!(fm[&prop::FLEX_WRAP], 1);
    assert_eq!(fm[&prop::JUSTIFY], Justify::Between as u32);
    assert_eq!(fm[&prop::ALIGN], Align::Center as u32);
    assert_eq!(bits_f32(fm[&prop::GAP]), 12.0);
    assert_eq!(bits_f32(fm[&prop::PADDING_T]), 8.0);
    assert_eq!(bits_f32(fm[&prop::PADDING_B]), 8.0);
    assert_eq!(bits_f32(fm[&prop::PADDING_L]), 16.0); // px-4 overrides p-2
    assert_eq!(bits_f32(fm[&prop::PADDING_R]), 16.0);
    assert_eq!(bits_f32(fm[&prop::MARGIN_T]), 6.0);
    assert_eq!(bits_f32(fm[&prop::MARGIN_L]), -8.0);

    // Sizing, fractions, negative insets
    let sz = parse_class_literal(
        "absolute -top-2 right-[-10px] w-1/2 h-full min-w-8 max-h-[200px] z-10",
    )
    .unwrap();
    let sm = base_map(&sz);
    assert_eq!(sm[&prop::POS_TYPE], PosType::Absolute as u32);
    assert_eq!(bits_f32(sm[&prop::INSET_T]), -8.0);
    assert_eq!(bits_f32(sm[&prop::INSET_R]), -10.0);
    assert_eq!(bits_f32(sm[&prop::WIDTH]), -0.5);
    assert_eq!(bits_f32(sm[&prop::HEIGHT]), SIZE_FULL);
    assert_eq!(bits_f32(sm[&prop::MIN_W]), 32.0);
    assert_eq!(bits_f32(sm[&prop::MAX_H]), 200.0);
    assert_eq!(sm[&prop::Z_INDEX], 10);

    // rounded-full rule
    let pill = parse_class_literal("w-12 h-8 rounded-full").unwrap();
    assert_eq!(bits_f32(base_map(&pill)[&prop::RADIUS]), 16.0);
    let bad_pill = parse_class_literal("w-12 rounded-full").unwrap_err();
    assert_eq!(bad_pill[0].code, StyleDiagnosticCode::Pui503);
    assert_eq!(bad_pill[0].token, "rounded-full");
    let bad_frac_pill = parse_class_literal("w-1/2 h-1/2 rounded-full").unwrap_err();
    assert_eq!(bad_frac_pill[0].code, StyleDiagnosticCode::Pui503);

    // 2D & 3D transforms + arc
    let xf = parse_class_literal(
        "translate-x-2 -translate-y-3 scale-95 scale-x-50 scale-y-125 -rotate-45 origin-top-left perspective-[400] rotate-x-[-30] rotate-y-[60] translate-z-[-10] skew-x-[15deg] arc-start-[45] arc-sweep-[-270] arc-width-[4]",
    )
    .unwrap();
    let xm = base_map(&xf);
    assert_eq!(bits_f32(xm[&prop::TRANSLATE_X]), 8.0);
    assert_eq!(bits_f32(xm[&prop::TRANSLATE_Y]), -12.0);
    assert!((bits_f32(xm[&prop::SCALE]) - 0.95).abs() < 1e-6);
    assert_eq!(bits_f32(xm[&prop::SCALE_X]), 0.5);
    assert_eq!(bits_f32(xm[&prop::SCALE_Y]), 1.25);
    assert_eq!(bits_f32(xm[&prop::ROTATE]), -45.0);
    assert_eq!(bits_f32(xm[&prop::ORIGIN_X]), -0.5);
    assert_eq!(bits_f32(xm[&prop::ORIGIN_Y]), -0.5);
    assert_eq!(bits_f32(xm[&prop::PERSPECTIVE]), 400.0);
    assert_eq!(bits_f32(xm[&prop::ROTATE_X]), -30.0);
    assert_eq!(bits_f32(xm[&prop::ROTATE_Y]), 60.0);
    assert_eq!(bits_f32(xm[&prop::TRANSLATE_Z]), -10.0);
    assert_eq!(bits_f32(xm[&prop::SKEW_X]), 15.0);
    assert_eq!(bits_f32(xm[&prop::ARC_START]), 45.0);
    assert_eq!(bits_f32(xm[&prop::ARC_SWEEP]), -270.0);
    assert_eq!(bits_f32(xm[&prop::ARC_WIDTH]), 4.0);
}

#[test]
fn variants_and_pui501_diagnostics() {
    let rec = parse_class_literal(
        "bg-indigo-500 text-lg focus:bg-indigo-300 focus:font-bold active:scale-95",
    )
    .unwrap();
    assert_eq!(base_map(&rec)[&prop::BG_COLOR], abgr(0x63, 0x66, 0xf1, 255));
    assert_eq!(
        variant_map(&rec.focus)[&prop::BG_COLOR],
        abgr(0xa5, 0xb4, 0xfc, 255)
    );
    assert_eq!(
        variant_map(&rec.focus)[&prop::FONT_SLOT],
        font_slot_for(18, true, false, None, &[]).unwrap()
    );
    assert!((bits_f32(variant_map(&rec.active)[&prop::SCALE]) - 0.95).abs() < 1e-6);

    // Unsupported variants produce PUI501 with exact spans & suggestions
    let lit = "p-2 hover:bg-white dark:bg-slate-900 md:flex";
    let errs = parse_class_literal(lit).unwrap_err();
    assert_eq!(errs.len(), 3);
    assert_eq!(errs[0].code, StyleDiagnosticCode::Pui501);
    assert_eq!(&lit[errs[0].span.clone()], "hover:bg-white");
    assert_eq!(errs[0].suggestion.as_deref(), Some("active:bg-white"));

    assert_eq!(errs[1].code, StyleDiagnosticCode::Pui501);
    assert_eq!(&lit[errs[1].span.clone()], "dark:bg-slate-900");
    assert_eq!(errs[1].suggestion.as_deref(), Some("bg-slate-900"));

    assert_eq!(errs[2].code, StyleDiagnosticCode::Pui501);
    assert_eq!(&lit[errs[2].span.clone()], "md:flex");
    assert_eq!(errs[2].suggestion.as_deref(), Some("flex"));

    // Pointer target allows `hover:`
    let mut ptr_compiler =
        StyleCompiler::with_theme(ThemeConfig::new().with_pointer(true)).unwrap();
    let hover_rec = ptr_compiler
        .parse_class_literal("bg-white hover:bg-amber-50")
        .unwrap();
    assert_eq!(
        variant_map(&hover_rec.hover)[&prop::BG_COLOR],
        abgr(0xff, 0xfb, 0xeb, 255)
    );
}

#[test]
fn canonical_deduplication_and_override_precedence() {
    let mut builder = StyleTableBuilder::new();
    let id1 = builder
        .compile_class_literal("flex items-center gap-4 bg-slate-900")
        .unwrap();
    let id2 = builder
        .compile_class_literal("  bg-slate-900   gap-4 items-center flex ")
        .unwrap();
    assert_eq!(id1, id2);
    assert_eq!(builder.records().len(), 1);

    // Different override precedence produces distinct records (`inset-0 top-2` vs `top-2 inset-0`).
    let id_top2 = builder.compile_class_literal("inset-0 top-2").unwrap();
    let id_top0 = builder.compile_class_literal("top-2 inset-0").unwrap();
    assert_ne!(id_top2, id_top0);
    assert_eq!(
        bits_f32(base_map(&builder.records()[id_top2 as usize])[&prop::INSET_T]),
        8.0
    );
    assert_eq!(
        bits_f32(base_map(&builder.records()[id_top0 as usize])[&prop::INSET_T]),
        0.0
    );

    // Empty literal compiles to STYLE_ID_NONE (-1) without creating a record.
    assert_eq!(builder.compile_class_literal("   ").unwrap(), STYLE_ID_NONE);
}

#[test]
fn conditional_enumeration_and_pui502_limit() {
    let mut builder = StyleTableBuilder::new();
    // cx("flex p-2", isDone && "opacity-50", tone === "warn" ? "bg-amber-500" : "bg-slate-800")
    let combos = builder
        .enumerate_conditional_segments(&[
            ClassSegment::Static("flex p-2".to_owned()),
            ClassSegment::Optional("opacity-50".to_owned()),
            ClassSegment::Branches(vec!["bg-amber-500".to_owned(), "bg-slate-800".to_owned()]),
        ])
        .unwrap();
    assert_eq!(combos.len(), 4);
    assert_eq!(combos[0].choice_indices, vec![0, 0, 0]);
    assert_eq!(combos[0].combined_literal, "flex p-2 bg-amber-500");
    assert_eq!(combos[3].choice_indices, vec![0, 1, 1]);
    assert_eq!(
        combos[3].combined_literal,
        "flex p-2 opacity-50 bg-slate-800"
    );

    // Exactly 256 combinations (2^8) succeeds!
    let eight_flags: Vec<ClassSegment> = [
        "p-1", "m-1", "gap-1", "grow", "shrink-0", "border", "rounded", "shadow",
    ]
    .into_iter()
    .map(|s| ClassSegment::Optional(s.to_owned()))
    .collect();
    let ok_256 = builder
        .enumerate_conditional_segments(&eight_flags)
        .unwrap();
    assert_eq!(ok_256.len(), 256);
    assert_eq!(ok_256[0].style_id, STYLE_ID_NONE); // all 8 flags false -> "" -> -1

    // 257+ combinations (2^9 = 512) fails with PUI502!
    let mut nine_flags = eight_flags;
    nine_flags.push(ClassSegment::Optional("text-center".to_owned()));
    let err_512 = builder
        .enumerate_conditional_segments(&nine_flags)
        .unwrap_err();
    assert_eq!(err_512[0].code, StyleDiagnosticCode::Pui502);
    assert!(err_512[0].message.contains("512"));

    // Massive 2^100 product does not overflow or hang!
    let huge: Vec<ClassSegment> = (0..100)
        .map(|_| ClassSegment::Optional("p-1".to_owned()))
        .collect();
    let err_huge = builder.enumerate_conditional_segments(&huge).unwrap_err();
    assert_eq!(err_huge[0].code, StyleDiagnosticCode::Pui502);
}

#[test]
fn pui503_unknown_class_offsets_and_suggestions() {
    let lit =
        "  flex-col items-centre  hiden txt-center bg-slate-901 rotate-x-40 bg-blue focus:spni ";
    let errs = parse_class_literal(lit).unwrap_err();
    assert_eq!(errs.len(), 7);
    for d in &errs {
        assert_eq!(d.code, StyleDiagnosticCode::Pui503);
        assert_eq!(&lit[d.span.clone()], d.token);
    }
    assert_eq!(errs[0].token, "items-centre");
    assert_eq!(errs[0].suggestion.as_deref(), Some("items-center"));

    assert_eq!(errs[1].token, "hiden");
    assert_eq!(errs[1].suggestion.as_deref(), Some("hidden"));

    assert_eq!(errs[2].token, "txt-center");
    assert_eq!(errs[2].suggestion.as_deref(), Some("text-center"));

    assert_eq!(errs[3].token, "bg-slate-901");
    assert_eq!(errs[3].suggestion.as_deref(), Some("bg-slate-900"));

    assert_eq!(errs[4].token, "rotate-x-40");
    assert_eq!(errs[4].suggestion.as_deref(), Some("rotate-x-[40]"));

    assert_eq!(errs[5].token, "bg-blue");
    assert_eq!(errs[5].suggestion.as_deref(), Some("bg-blue-500"));

    // Also verify `unknown_utilities` and `suspect_class_literal` parity with `tailwind.test.ts`
    assert_eq!(
        unknown_utilities(
            "flex-row items-center gap-2 transition-colors duration-150 animate-spin"
        ),
        Vec::<String>::new()
    );
    assert_eq!(unknown_utilities("hover:bg-red-500"), Vec::<String>::new());
    assert_eq!(
        unknown_utilities("rounded-full bg-red-500"),
        Vec::<String>::new()
    );
    assert_eq!(unknown_utilities("animate-loop-[0s]"), Vec::<String>::new());
    assert_eq!(
        unknown_utilities("animate-loop-[4x]"),
        vec!["animate-loop-[4x]".to_owned()]
    );

    assert_eq!(
        suspect_class_literal("text-xl font-bold txt-center"),
        Some(vec!["txt-center".to_owned()])
    );
    assert_eq!(suspect_class_literal("Tap to start"), None);
    assert_eq!(suspect_class_literal("flex wrong-one"), None);
}

#[test]
fn theme_ts_compile_time_evaluation_and_dcst_inspector() {
    let theme_src = r##"
        import { defineTheme } from "perceus-ui";

        export default defineTheme({
            colors: {
                brand: "#3b82f6",
                surface: {
                    100: "#f1f5f9",
                    900: "#0f172a",
                },
            },
            spacing: {
                header: 44,
            },
            fontSlots: [
                { slot: 24, px: 13, face: "regular", lineHeight: 18 },
            ],
            keyframes: {
                popIn: {
                    from: { transform: "translateY(20px) scale(0.9)", opacity: 0 },
                    to: { transform: "translateY(0px) scale(1)", opacity: 1 },
                },
            },
            animation: {
                popIn: { value: "popIn 250ms ease-out both", loop: "1s" },
            },
            tickHz: 60,
        });
    "##;
    let theme = ThemeConfig::from_theme_ts(theme_src).unwrap();
    let mut compiler = StyleCompiler::with_theme(theme).unwrap();

    let id0 = compiler
        .compile_class_literal("h-header bg-brand text-surface-100 text-[13px] animate-popIn")
        .unwrap();
    let id1 = compiler
        .compile_class_literal("bg-surface-900/50 focus:bg-brand transition-colors duration-200")
        .unwrap();
    assert_eq!(id0, 0);
    assert_eq!(id1, 1);

    let compiled = compiler.finish().unwrap();
    let decoded = decode_style_table(&compiled.bin).unwrap();
    assert_eq!(decoded.styles, compiled.records);
    assert_eq!(decoded.anims, compiled.anims);

    let summary = inspect_style_table(&compiled.bin).unwrap();
    assert_eq!(summary.magic, STYLE_MAGIC);
    assert_eq!(summary.version, STYLE_VERSION);
    assert_eq!(summary.record_count, 2);
    assert_eq!(summary.focus_variant_count, 1);
    assert_eq!(summary.transition_count, 1);
    assert_eq!(summary.animated_record_count, 1);
    assert_eq!(summary.animation_count, 1);
    assert!(summary.used_font_slots.contains(&24));
    assert!(summary.to_string().contains("DCST v2 style table"));
}

#[test]
fn pak_and_pkb_round_trip_and_tamper_checks() {
    // NIST SHA-256 vectors
    assert_eq!(
        hex_encode(&pkb::sha256(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        hex_encode(&pkb::sha256(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    // Build initial .pak with baked font slot 2 and 12
    let initial_pak = pack_pak(&[
        PakBlob {
            key: "ui:img.logo".to_owned(),
            dtype: pak::dtype::U8,
            data: vec![1, 2, 3, 4, 5],
        },
        PakBlob {
            key: "ui:font.2".to_owned(),
            dtype: pak::dtype::U8,
            data: vec![0xaa; 20],
        },
    ])
    .unwrap();
    let unpacked_pak = unpack_pak(&initial_pak).unwrap();
    assert_eq!(unpacked_pak.len(), 2);
    // Sorted by key: `ui:font.2` comes before `ui:img.logo`
    assert_eq!(unpacked_pak[0].key, "ui:font.2");
    assert_eq!(unpacked_pak[1].key, "ui:img.logo");

    // Compile styles using slot 2 (16px) -> succeeds; slot 12 (24px bold) -> fails missing font slot!
    let styles_ok = compile_classes(["p-4 bg-slate-900 text-base"]).unwrap();
    let patched_pak = patch_pak_with_dcst(&initial_pak, &styles_ok.bin).unwrap();
    let blobs_after = unpack_pak(&patched_pak).unwrap();
    assert_eq!(blobs_after.len(), 3);
    assert_eq!(
        blobs_after
            .iter()
            .find(|b| b.key == KEY_STYLES)
            .unwrap()
            .data,
        styles_ok.bin
    );

    let styles_missing_font = compile_classes(["text-2xl font-bold"]).unwrap();
    let font_err = patch_pak_with_dcst(&initial_pak, &styles_missing_font.bin).unwrap_err();
    assert!(
        matches!(font_err, PakError::MissingFontSlot { slot: 12, .. }),
        "unexpected error: {font_err:?}"
    );

    // Build source .pkb bundle (identity, plan, js, pak)
    let id_bytes = encode_identity(&PkbIdentity {
        output: "stopwatch".to_owned(),
        id: "m5.stopwatch".to_owned(),
        title: "StopWatch".to_owned(),
    })
    .unwrap();
    let src_bundle = PkbBundle {
        host_abi: 12,
        profile_hash: [0x42; 32],
        sections: vec![
            PkbSection {
                kind: pkb::section::PAK,
                bytes: initial_pak,
            },
            PkbSection {
                kind: pkb::section::IDENTITY,
                bytes: id_bytes,
            },
            PkbSection {
                kind: pkb::section::PLAN,
                bytes: br#"{"animation":"repaint"}"#.to_vec(),
            },
            PkbSection {
                kind: pkb::section::JS,
                bytes: b"globalThis.frame=()=>{};\0".to_vec(),
            },
        ],
    };
    let pkb_bytes = pack_pkb(&src_bundle).unwrap();
    let parsed_pkb = unpack_pkb(&pkb_bytes).unwrap();
    assert_eq!(parsed_pkb.host_abi, 12);
    assert_eq!(parsed_pkb.profile_hash, [0x42; 32]);
    // Sections sorted strictly ascending by kind: 1, 2, 3, 4
    let kinds: Vec<u32> = parsed_pkb.sections.iter().map(|s| s.kind).collect();
    assert_eq!(kinds, vec![1, 2, 3, 4]);
    assert_eq!(
        decode_identity(parsed_pkb.section(pkb::section::IDENTITY).unwrap())
            .unwrap()
            .id,
        "m5.stopwatch"
    );

    // Repack for Oxide with real compiled OXBC image + DCST styles!
    let oxbc =
        crate::engine::api::image::compile_script_image(b"const x = 1 + 2;", "app.js").unwrap();
    let oxide_pkb =
        repack_pkb_for_oxide(&pkb_bytes, &oxbc, Some(&styles_ok.bin), None, false).unwrap();
    let unpacked_oxide = unpack_pkb(&oxide_pkb).unwrap();
    assert!(unpacked_oxide.section(pkb::section::JS).is_none());
    let qjbc_raw = unpacked_oxide.section(pkb::section::BYTECODE).unwrap();
    let env = decode_qjbc_envelope(qjbc_raw).unwrap();
    assert_eq!(env.engine_abi, default_oxide_engine_abi());
    assert_eq!(env.bytecode, oxbc);

    // Tamper detection: payloads start after 64B header + 4 * 16B section entries = byte 128.
    // Flipping a payload byte trips footer hash; repairing footer trips payload hash.
    let first_payload_off =
        BUNDLE_HEADER_SIZE + unpacked_oxide.sections.len() * BUNDLE_SECTION_SIZE;
    let mut tampered = oxide_pkb.clone();
    tampered[first_payload_off] ^= 0xff;
    assert!(matches!(
        unpack_pkb(&tampered),
        Err(PkbError::FooterHashMismatch { .. })
    ));

    let end = tampered.len() - BUNDLE_FOOTER_SIZE;
    let repaired_footer = pkb::fnv1a64(&[&tampered[..end]]).to_le_bytes();
    tampered[end..].copy_from_slice(&repaired_footer);
    assert!(matches!(
        unpack_pkb(&tampered),
        Err(PkbError::PayloadHashMismatch { .. })
    ));
}

#[test]
fn pocketjs_bun_byte_for_byte_differential_oracle() {
    let bun_bin = Path::new("/Users/eric/.vite-plus/bin/bun");
    let pocket_root = Path::new("/Users/eric/projects/m5stack-firmware/third_party/pocketjs");
    let tailwind_ts = pocket_root.join("framework/compiler/tailwind.ts");
    if !bun_bin.is_file() || !tailwind_ts.is_file() {
        eprintln!(
            "skipping PocketJS bun differential oracle (bun={}, tailwind.ts={})",
            bun_bin.display(),
            tailwind_ts.display()
        );
        return;
    }

    // 62 class literals exercising every utility family, palette color, arbitrary hex,
    // spacing scale, negative arbitrary values, font slot, variant, bevel, rounded-full,
    // 2D/3D transform, arc primitive, transition, built-in & custom animation, and deduplication!
    let corpus: &[&str] = &[
        // 1-10: Flex & layout
        "flex flex-row justify-between items-center gap-4 flex-wrap",
        "flex-wrap gap-4 items-center justify-between flex-row flex", // reordered duplicate of #0
        "flex flex-col items-stretch justify-start gap-0",
        "flex-1 min-w-0 min-h-0",
        "grow shrink-0 basis-8",
        "grow-0 basis-[44px]",
        "hidden overflow-hidden",
        "contain-strict w-[120] h-[80]",
        "w-[64] h-[64] layout-baked",
        "relative w-full h-full",
        // 11-20: Positioning, insets, sizing, spacing, negative arbitrary values
        "absolute inset-0 z-10",
        "absolute inset-4 top-2 right-[-6px] bottom-[-12] left-0 z-0",
        "p-0 m-0",
        "p-2.5 px-4 py-1.5",
        "pt-1 pr-2 pb-3 pl-4 mt-5 mr-6 mb-7 ml-8",
        "mx-3 my-2 m-[-4px] p-[11px]",
        "w-16 h-12 min-w-4 min-h-6 max-w-40 max-h-[240px]",
        "w-[123px] h-[45]",
        "cursor-default",
        "cursor-pointer",
        // 21-35: All 19 palette families + white/black/transparent + arbitrary hex + gradients
        "cursor-text text-wrap bg-slate-950 text-gray-100 border-zinc-700",
        "cursor-not-allowed text-nowrap bg-red-500 text-orange-200 border-amber-400",
        "bg-yellow-300 text-green-900 border-emerald-600",
        "bg-teal-800 text-cyan-100 border-sky-500",
        "bg-blue-600 text-indigo-50 border-violet-400",
        "bg-purple-700 text-fuchsia-200 border-pink-500",
        "bg-rose-900 text-white border-black",
        "bg-transparent text-[#abc] border-[#112233]",
        "bg-[#ff00aa80] text-[#01020304] border-[#fff]",
        "bg-gradient-to-t from-slate-900 to-slate-700",
        "bg-gradient-to-b from-indigo-500 via-[#4263eb] to-transparent",
        "bg-gradient-to-l from-emerald-400 via-teal-500 to-cyan-600",
        "bg-gradient-to-r from-[#112233] to-[#445566ff]",
        // 36-44: Borders, radius, rounded-full, bevels, shadows, opacity
        "border border-white rounded shadow opacity-100",
        "border-2 rounded-sm shadow-md opacity-75",
        "border-4 rounded-md shadow-lg opacity-50",
        "border-8 rounded-lg opacity-25",
        "border-[5] rounded-xl opacity-0",
        "rounded-[14px] border-[1.5px]",
        "w-12 h-8 rounded-full bg-indigo-500",
        "bevel-[#fff,#000]",
        "bevel-[#ffffff,#000000,#dfdfdf,#808080] bevel-w-[2]",
        // 45-52: Typography & font slots (built-in + custom slot bindings)
        "text-2xs text-left",
        "text-xs font-bold text-center",
        "text-sm font-normal text-right leading-5",
        "text-base font-mono",
        "text-lg tracking-wide leading-[22px]",
        "text-xl font-bold tracking-wide",
        "text-2xl",
        "text-4xl font-bold",
        "text-5xl font-bold",
        "text-[13px]",
        "text-lg font-display",
        // 53-58: 2D & 3D transforms, origin, arc primitive
        "translate-x-2 translate-y-[-10px] scale-95 scale-x-50 scale-y-125 rotate-45",
        "origin-center rotate-0 scale-100",
        "origin-top-left origin-bottom-right",
        "origin-top origin-bottom origin-left origin-right",
        "perspective-[380] rotate-x-[-40] rotate-y-[90] translate-z-[-12] skew-x-[-12]",
        "arc-start-[45] arc-sweep-[-315] arc-width-[5] bg-cyan-400",
        // 59-65: Variants (focus:, active:, hover:), transitions, and animations
        "bg-indigo-500 focus:bg-indigo-300 active:scale-95 hover:bg-indigo-400",
        "bevel-[#fff,#000] active:bevel-[#000,#fff] focus:border-white",
        "text-sm focus:font-bold active:text-amber-300 hover:translate-y-[-1px]",
        "transition duration-200 ease-in delay-50",
        "transition-all duration-300 ease-spring delay-16",
        "transition-colors ease-out-back",
        "transition-opacity transition-transform ease-linear",
        "w-20 duration-300",
        "animate-spin",
        "animate-ping",
        "animate-pulse",
        "animate-bounce",
        "animate-pop",
        "animate-blink animate-loop-[2s]",
        "animate-slideBack",
    ];
    assert!(corpus.len() >= 50);

    // Compile in Rust with identical custom font slots, animations, and pointer=true
    let theme = ThemeConfig::new()
        .with_pointer(true)
        .with_font_slot(AppFontSlotBinding {
            slot: 24,
            px: 13,
            face: "regular".to_owned(),
            line_height: None,
        })
        .with_font_slot(AppFontSlotBinding {
            slot: 26,
            px: 18,
            face: "display".to_owned(),
            line_height: None,
        })
        .with_keyframes(
            "pop",
            vec![
                (
                    "from".to_owned(),
                    vec![
                        (
                            "transform".to_owned(),
                            KeyframeValue::from("translateY(40px) scale(0.8)"),
                        ),
                        ("opacity".to_owned(), KeyframeValue::Num(0.0)),
                    ],
                ),
                (
                    "60%".to_owned(),
                    vec![
                        (
                            "transform".to_owned(),
                            KeyframeValue::from("translateY(-3px) scale(1.05)"),
                        ),
                        ("opacity".to_owned(), KeyframeValue::Num(1.0)),
                    ],
                ),
                (
                    "to".to_owned(),
                    vec![
                        (
                            "transform".to_owned(),
                            KeyframeValue::from("translateY(0px) scale(1)"),
                        ),
                        ("opacity".to_owned(), KeyframeValue::Num(1.0)),
                    ],
                ),
            ],
        )
        .with_animation("pop", "pop 0.5s ease-in-out 0.2s both")
        .with_keyframes(
            "in",
            vec![
                (
                    "from".to_owned(),
                    vec![("opacity".to_owned(), KeyframeValue::Num(0.0))],
                ),
                (
                    "to".to_owned(),
                    vec![("opacity".to_owned(), KeyframeValue::Num(1.0))],
                ),
            ],
        )
        .with_keyframes(
            "out",
            vec![
                (
                    "from".to_owned(),
                    vec![("opacity".to_owned(), KeyframeValue::Num(1.0))],
                ),
                (
                    "to".to_owned(),
                    vec![("opacity".to_owned(), KeyframeValue::Num(0.0))],
                ),
            ],
        )
        .with_animation("blink", "in 0.3s linear both, out 0.3s linear 1s forwards")
        .with_keyframes(
            "slide",
            vec![
                (
                    "from".to_owned(),
                    vec![("translateX".to_owned(), KeyframeValue::Num(0.0))],
                ),
                (
                    "75%".to_owned(),
                    vec![("translateX".to_owned(), KeyframeValue::Num(30.0))],
                ),
                (
                    "to".to_owned(),
                    vec![("translateX".to_owned(), KeyframeValue::Num(40.0))],
                ),
            ],
        )
        .with_animation("slideBack", "slide 1s linear reverse");

    let rust_compiled = compile_classes_with_theme(corpus.iter().copied(), theme).unwrap();

    // Also build a .pak and .pkb in Rust to compare byte-for-byte with PocketJS `pak.ts` & `bundle.ts`!
    let rust_pak = pack_pak(&[
        PakBlob {
            key: KEY_STYLES.to_owned(),
            dtype: pak::dtype::U8,
            data: rust_compiled.bin.clone(),
        },
        PakBlob {
            key: "ui:font.2".to_owned(),
            dtype: pak::dtype::U8,
            data: vec![1, 2, 3, 4, 5, 6, 7],
        },
    ])
    .unwrap();

    let rust_identity = encode_identity(&PkbIdentity {
        output: "demo".to_owned(),
        id: "pui.demo".to_owned(),
        title: "Perceus Demo".to_owned(),
    })
    .unwrap();
    let rust_qjbc = encode_qjbc_envelope(&[0xab; 32], b"OXBC\x04\x00testpayload").unwrap();
    let rust_pkb = pack_pkb(&PkbBundle {
        host_abi: 12,
        profile_hash: [0x33; 32],
        sections: vec![
            PkbSection {
                kind: pkb::section::IDENTITY,
                bytes: rust_identity,
            },
            PkbSection {
                kind: pkb::section::PAK,
                bytes: rust_pak.clone(),
            },
            PkbSection {
                kind: pkb::section::BYTECODE,
                bytes: rust_qjbc,
            },
        ],
    })
    .unwrap();

    // Build JS array literal of corpus strings for Bun
    let mut js_corpus = String::from("[");
    for (idx, lit) in corpus.iter().enumerate() {
        if idx > 0 {
            js_corpus.push(',');
        }
        js_corpus.push('"');
        for ch in lit.chars() {
            match ch {
                '\\' => js_corpus.push_str("\\\\"),
                '"' => js_corpus.push_str("\\\""),
                c => js_corpus.push(c),
            }
        }
        js_corpus.push('"');
    }
    js_corpus.push(']');

    let js_script = format!(
        r#"
        import {{ compileClasses, registerClassTarget, registerFontSlots }} from "./framework/compiler/tailwind.ts";
        import {{ registerAnimationTheme, resetAnimationBake, setAnimationTickRate }} from "./framework/compiler/animation.ts";
        import {{ pack, PAK_DTYPE }} from "./framework/compiler/pak.ts";
        import {{ BUNDLE_SECTION, encodeBundle, encodeBytecodeEnvelope, encodeIdentity }} from "./contracts/spec/bundle.ts";

        resetAnimationBake();
        setAnimationTickRate(60);
        registerClassTarget({{ pointer: true }});
        registerFontSlots([
            {{ slot: 24, px: 13, face: "regular" }},
            {{ slot: 26, px: 18, face: "display" }},
        ], ["display"]);
        registerAnimationTheme({{
            keyframes: {{
                pop: {{
                    from: {{ transform: "translateY(40px) scale(0.8)", opacity: 0 }},
                    "60%": {{ transform: "translateY(-3px) scale(1.05)", opacity: 1 }},
                    to: {{ transform: "translateY(0px) scale(1)", opacity: 1 }},
                }},
                in: {{ from: {{ opacity: 0 }}, to: {{ opacity: 1 }} }},
                out: {{ from: {{ opacity: 1 }}, to: {{ opacity: 0 }} }},
                slide: {{ from: {{ translateX: 0 }}, "75%": {{ translateX: 30 }}, to: {{ translateX: 40 }} }},
            }},
            animation: {{
                pop: "pop 0.5s ease-in-out 0.2s both",
                blink: "in 0.3s linear both, out 0.3s linear 1s forwards",
                slideBack: "slide 1s linear reverse",
            }},
        }});

        const corpus = {js_corpus};
        const c = compileClasses(corpus);
        const pakBytes = pack([
            {{ key: "ui:styles", dtype: PAK_DTYPE.u8, data: c.bin }},
            {{ key: "ui:font.2", dtype: PAK_DTYPE.u8, data: new Uint8Array([1, 2, 3, 4, 5, 6, 7]) }},
        ]);
        const idBytes = encodeIdentity({{ output: "demo", id: "pui.demo", title: "Perceus Demo" }});
        const qjbc = encodeBytecodeEnvelope({{
            engineAbi: "sha256:" + "ab".repeat(32),
            bytecode: new TextEncoder().encode("OXBC\x04\x00testpayload"),
        }});
        const pkbBytes = encodeBundle({{
            hostAbi: 12,
            profileHash: "sha256:" + "33".repeat(32),
            sections: [
                {{ kind: BUNDLE_SECTION.identity, bytes: idBytes }},
                {{ kind: BUNDLE_SECTION.pak, bytes: pakBytes }},
                {{ kind: BUNDLE_SECTION.bytecode, bytes: qjbc }},
            ],
        }});

        const hex = (u8) => Buffer.from(u8).toString("hex");
        console.log("DCST:" + hex(c.bin));
        console.log("SLOTS:" + c.usedFontSlots.join(","));
        console.log("PAK:" + hex(pakBytes));
        console.log("PKB:" + hex(pkbBytes));
        for (const lit of corpus) {{
            console.log("ID:" + c.ids[lit] + ":" + lit);
        }}
        "#
    );

    let output = Command::new(bun_bin)
        .arg("-e")
        .arg(&js_script)
        .current_dir(pocket_root)
        .output()
        .expect("failed to execute bun differential oracle");

    assert!(
        output.status.success(),
        "bun oracle failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("valid utf8 from bun");
    let mut ts_dcst: Option<Vec<u8>> = None;
    let mut ts_slots: Option<Vec<u32>> = None;
    let mut ts_pak: Option<Vec<u8>> = None;
    let mut ts_pkb: Option<Vec<u8>> = None;
    let mut ts_ids: Vec<(String, u16)> = Vec::new();

    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("DCST:") {
            ts_dcst = Some(hex_decode(rest));
        } else if let Some(rest) = line.strip_prefix("SLOTS:") {
            ts_slots = Some(
                rest.split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.parse::<u32>().unwrap())
                    .collect(),
            );
        } else if let Some(rest) = line.strip_prefix("PAK:") {
            ts_pak = Some(hex_decode(rest));
        } else if let Some(rest) = line.strip_prefix("PKB:") {
            ts_pkb = Some(hex_decode(rest));
        } else if let Some(rest) = line.strip_prefix("ID:") {
            let (id_str, lit) = rest.split_once(':').unwrap();
            ts_ids.push((lit.to_owned(), id_str.parse::<u16>().unwrap()));
        }
    }

    let ts_dcst = ts_dcst.expect("missing DCST line");
    let ts_slots = ts_slots.expect("missing SLOTS line");
    let ts_pak = ts_pak.expect("missing PAK line");
    let ts_pkb = ts_pkb.expect("missing PKB line");

    assert_eq!(
        ts_slots, rust_compiled.used_font_slots,
        "usedFontSlots mismatch"
    );
    for (lit, expected_id) in &ts_ids {
        assert_eq!(
            rust_compiled.ids.get(lit).copied(),
            Some(*expected_id),
            "style_id mismatch for literal `{lit}`"
        );
    }
    assert_eq!(
        rust_compiled.bin,
        ts_dcst,
        "DCST styles.bin byte-for-byte mismatch!\nRust ({}B): {}\nTS   ({}B): {}",
        rust_compiled.bin.len(),
        hex_encode(&rust_compiled.bin),
        ts_dcst.len(),
        hex_encode(&ts_dcst)
    );
    assert_eq!(rust_pak, ts_pak, "PAK container byte-for-byte mismatch!");
    assert_eq!(rust_pkb, ts_pkb, "PKBD .pkb bundle byte-for-byte mismatch!");
}
