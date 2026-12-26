use boxcraft_remote::{
    GuestPreview, MAX_REMOTE_CLICK_COUNT, MAX_REMOTE_KEY_LEN, MAX_REMOTE_SCROLL_NOTCHES, MAX_REMOTE_TEXT_LEN,
    PREVIEW_HEIGHT, PREVIEW_WIDTH, map_display_point, validate_remote_click, validate_remote_key,
    validate_remote_scroll, validate_remote_text,
};
use proptest::collection::vec;
use proptest::prelude::{Strategy, any, prop_assert, prop_assert_eq, prop_assert_ne, prop_oneof, proptest};

fn frame_case() -> impl Strategy<Value = (usize, usize, Vec<u8>)> {
    // Cover tiny, exact-bound, and oversized (wide, tall, both) framebuffers without blowing up memory.
    prop_oneof![
        (1_usize..=40, 1_usize..=40),
        (PREVIEW_WIDTH..=PREVIEW_WIDTH + 40, 1_usize..=20),
        (1_usize..=20, PREVIEW_HEIGHT..=PREVIEW_HEIGHT + 40),
        (PREVIEW_WIDTH + 1..=PREVIEW_WIDTH + 16, PREVIEW_HEIGHT + 1..=PREVIEW_HEIGHT + 16),
    ]
    .prop_flat_map(|(w, h)| {
        // Seed a small pattern and expand deterministically to w * h * 4 RGBA bytes so proptest stays fast.
        (proptest::strategy::Just(w), proptest::strategy::Just(h), vec(any::<u8>(), 4..=64))
    })
    .prop_map(|(w, h, pat)| {
        let len = w * h * 4;
        let rgba: Vec<u8> = (0..len).map(|i| pat[i % pat.len()].wrapping_add((i / 4) as u8)).collect();
        (w, h, rgba)
    })
}

proptest! {
    #![proptest_config(craft_testkit::prop::config(128))]

    #[test]
    fn guest_preview_downscales_within_bounds_preserves_legacy_wire_and_deduplicates_unchanged_frames(
        (width, height, rgba) in frame_case(),
    ) {
        let id = boxcraft_model::MachineId::from_u128(42);

        // Legacy mode (if_none_match = None) emits strictly the 4 legacy wire fields and decodes cleanly.
        let legacy = GuestPreview::from_rgba_if_changed(id, width, height, &rgba, None).unwrap();
        prop_assert!((1..=PREVIEW_WIDTH).contains(&legacy.width));
        prop_assert!((1..=PREVIEW_HEIGHT).contains(&legacy.height));
        let legacy_json = serde_json::to_value(&legacy).unwrap();
        let keys: Vec<&str> = legacy_json.as_object().unwrap().keys().map(String::as_str).collect();
        prop_assert_eq!(keys.len(), 4);
        let round_trip: GuestPreview = serde_json::from_value(legacy_json).unwrap();
        prop_assert!(round_trip == legacy);

        let decoded = legacy.rgb().unwrap();
        prop_assert_eq!(decoded.len(), legacy.width * legacy.height * 3);
        // Spot-check first and last sampled pixels match nearest-neighbor RGBA -> RGB projection.
        prop_assert_eq!(&decoded[0..3], &rgba[0..3]);
        let last_src = (((legacy.height - 1) * height / legacy.height) * width
            + ((legacy.width - 1) * width / legacy.width))
            * 4;
        prop_assert_eq!(&decoded[decoded.len() - 3..], &rgba[last_src..last_src + 3]);

        // Live mode (if_none_match = Some(0)) attaches dimensions + non-zero hash.
        let live = GuestPreview::from_rgba_if_changed(id, width, height, &rgba, Some(0)).unwrap();
        prop_assert!(!live.unchanged);
        prop_assert_ne!(live.frame_hash, 0);
        prop_assert_eq!(live.source_width, Some(width));
        prop_assert_eq!(live.source_height, Some(height));
        prop_assert_eq!(live.rgb().unwrap(), decoded);

        // Matching if_none_match skips pixel payload and refuses rgb() decoding.
        let same = GuestPreview::from_rgba_if_changed(id, width, height, &rgba, Some(live.frame_hash)).unwrap();
        prop_assert!(same.unchanged);
        prop_assert!(same.rgb_base64.is_empty());
        prop_assert_eq!(same.frame_hash, live.frame_hash);
        prop_assert!(same.rgb().is_err());

        // Flipping pixel 0's red channel must produce a fresh frame payload with unchanged == false.
        let mut modified = rgba;
        modified[0] ^= 0xff;
        let changed = GuestPreview::from_rgba_if_changed(id, width, height, &modified, Some(live.frame_hash)).unwrap();
        prop_assert!(!changed.unchanged);
        prop_assert_ne!(changed.frame_hash, live.frame_hash);
        prop_assert_eq!(changed.rgb().unwrap()[0], modified[0]);
    }

    #[test]
    fn map_display_point_always_lands_within_source_bounds_or_rejects_invalid_inputs(
        norm_x in any::<f32>(),
        norm_y in any::<f32>(),
        width in 0_usize..=17000,
        height in 0_usize..=17000,
    ) {
        let mapped = map_display_point(norm_x, norm_y, width, height);
        let valid = norm_x.is_finite()
            && norm_y.is_finite()
            && (1..=16384).contains(&width)
            && (1..=16384).contains(&height);
        if valid {
            let (x, y) = mapped.unwrap();
            prop_assert!(usize::from(x) < width);
            prop_assert!(usize::from(y) < height);
        } else {
            prop_assert_eq!(mapped, None);
        }
    }

    #[test]
    fn remote_input_validators_enforce_documented_bounds_without_panicking(
        key in prop_oneof![
            "[!-~]{1,64}",
            "[!-~]{65,96}",
            "[ -~\t\r\n]{0,80}",
            ".*",
        ],
        text in prop_oneof![
            "[ -~\t\n]{1,256}",
            "([ -~]|\\r\\n|\\r|\\t|\\n){0,270}",
            ".*",
        ],
        click_count in any::<u8>(),
        scroll_notches in any::<i8>(),
    ) {
        let key_ok = !key.is_empty()
            && key.len() <= MAX_REMOTE_KEY_LEN
            && key.bytes().all(|b| b.is_ascii_graphic());
        prop_assert_eq!(validate_remote_key(&key).is_ok(), key_ok);

        let normalized = text.replace("\r\n", "\n");
        let text_ok = !normalized.is_empty()
            && normalized.chars().count() <= MAX_REMOTE_TEXT_LEN
            && normalized.chars().all(|c| (' '..='~').contains(&c) || matches!(c, '\n' | '\t'));
        prop_assert_eq!(validate_remote_text(&text).is_ok(), text_ok);

        let click_ok = (1..=MAX_REMOTE_CLICK_COUNT).contains(&click_count);
        prop_assert_eq!(validate_remote_click(click_count).is_ok(), click_ok);

        let scroll_ok = scroll_notches != 0
            && (-MAX_REMOTE_SCROLL_NOTCHES..=MAX_REMOTE_SCROLL_NOTCHES).contains(&scroll_notches);
        prop_assert_eq!(validate_remote_scroll(scroll_notches).is_ok(), scroll_ok);
    }
}
