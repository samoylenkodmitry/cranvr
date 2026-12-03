use super::*;

fn sample_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(rgba).unwrap();
    }
    out
}

#[test]
fn freehand_selection_records_polygon_and_rejects_tiny_clicks() {
    let mut draft = SelectionDraft::default();
    draft.begin([0.5, 0.5]);
    draft.drag([0.502, 0.502]);
    assert!(draft.finish().is_none(), "accidental tap must not submit a cutout");

    draft.begin([0.2, 0.2]);
    for i in 1..=20 {
        let t = i as f32 / 20.0;
        draft.drag([0.2 + 0.4 * t, 0.2]);
    }
    draft.drag([0.6, 0.6]);
    draft.drag([0.2, 0.6]);
    assert!(draft.preview_polygon().len() >= 4);
    let finished = draft.finish().expect("valid freehand polygon");
    assert!(finished.polygon_uv.len() >= 3);
    assert!(finished.polygon_uv.len() <= MAX_CUTOUT_POINTS);
    assert!((finished.bounds_uv[0] - 0.2).abs() < 1e-4);
    assert!((finished.bounds_uv[2] - 0.6).abs() < 1e-4);
}

#[test]
fn rectangle_selection_normalizes_reverse_drag_direction() {
    let mut draft = SelectionDraft { mode: ShapeMode::Rectangle, ..Default::default() };
    draft.begin([0.8, 0.7]);
    draft.drag([0.3, 0.2]);
    let finished = draft.finish().expect("valid rectangle");
    assert_eq!(finished.polygon_uv, vec![[0.3, 0.2], [0.8, 0.2], [0.8, 0.7], [0.3, 0.7]]);
    assert_eq!(finished.bounds_uv, [0.3, 0.2, 0.8, 0.7]);
}

#[test]
fn simplify_to_limit_bounds_dense_freehand_loop() {
    let dense: Vec<[f32; 2]> = (0..1200)
        .map(|i| {
            let angle = std::f32::consts::TAU * i as f32 / 1200.0;
            [0.5 + 0.3 * angle.cos(), 0.5 + 0.3 * angle.sin()]
        })
        .collect();
    let reduced = simplify_to_limit(&dense, MAX_CUTOUT_POINTS);
    assert!(reduced.len() <= MAX_CUTOUT_POINTS);
    assert!(reduced.len() >= 8);
}

#[test]
fn spawn_pose_lifts_cutout_in_front_of_flat_and_curved_displays() {
    let panel = Pose::at([0.0, 0.0, -0.5]);
    let (flat_pose, width) = spawn_pose_and_width(&panel, [1.6, 0.9], None, [0.25, 0.25, 0.75, 0.75]);
    assert!((flat_pose.position[2] - (-0.5 + CUTOUT_SPAWN_LIFT_M)).abs() < 1e-4);
    assert!((width - 0.8).abs() < 1e-4);

    let (curved_pose, _) = spawn_pose_and_width(&panel, [3.0, 1.6875], Some(1.5), [0.8, 0.4, 0.9, 0.6]);
    let normal = curved_pose.rotate([0.0, 0.0, 1.0]);
    assert!(normal[0] < -0.3 && normal[2] > 0.5, "curved cutout must face inward toward viewer: {normal:?}");
}

#[test]
fn cutout_store_round_trip_decodes_png_and_manages_lifecycle() {
    let store = CutoutStore::new();
    store.start_selecting(1);
    assert_eq!(store.selecting_stream(), Some(1));

    let sel = FinishedSelection {
        polygon_uv: vec![[0.1, 0.1], [0.5, 0.1], [0.5, 0.5]],
        bounds_uv: [0.1, 0.1, 0.5, 0.5],
    };
    let req = store.prepare_request(1, sel, Pose::at([0.1, 0.2, -0.4]), 0.6);
    assert_eq!(store.selecting_stream(), None);

    let png = sample_png(4, 2, &[255, 0, 0, 255, 0, 0, 0, 0, 0, 255, 0, 255, 0, 0, 0, 0, 0, 0, 255, 255, 0, 0, 0, 0, 255, 255, 0, 255, 0, 0, 0, 0]);
    store.on_image(CutoutImage {
        id: req.id,
        size_px: [4, 2],
        bounds_uv: [0.1, 0.1, 0.5, 0.5],
        png,
        saved_path: Some("/Pictures/cranvr/cranvr-cutout-1.png".to_string()),
        error: None,
    });

    assert_eq!(store.visible_ids(), vec![req.id]);
    let piece = store.piece(req.id).expect("decoded cutout piece");
    assert_eq!(piece.size_px, [4, 2]);
    assert!((piece.width - 0.6).abs() < 1e-5);
    assert!(store.notice().unwrap_or_default().contains("cranvr-cutout-1.png"));
    assert_eq!(store.notice_for_stream(1).map(|n| n.stream), Some(Some(1)));
    assert!(store.notice_for_stream(2).is_none());

    // Moved pose and resized width persist across Hide -> Show.
    let moved = Pose::at([0.4, 0.3, -0.8]);
    store.update_placement(req.id, moved, 1.15);
    store.toggle_visible(req.id);
    assert!(store.visible_ids().is_empty());
    store.toggle_visible(req.id);
    assert_eq!(store.visible_ids(), vec![req.id]);
    let restored = store.piece(req.id).expect("restored cutout piece");
    assert_eq!(restored.pose, moved);
    assert!((restored.width - 1.15).abs() < 1e-5);

    // Entering a game hides room cutouts and cancels active selection; leaving restores room cutouts.
    store.start_selecting(1);
    store.set_in_game(true);
    assert_eq!(store.selecting_stream(), None);
    assert!(store.visible_ids().is_empty());
    store.toggle_visible(req.id);
    assert_eq!(store.visible_ids(), vec![req.id]);
    store.set_in_game(false);
    assert_eq!(store.visible_ids(), vec![req.id]);

    store.remove(req.id);
    assert!(store.piece(req.id).is_none());
}

#[test]
fn cutout_store_cancels_only_matching_stream_and_clears_pending_on_disconnect() {
    let store = CutoutStore::new();
    store.start_selecting(2);
    store.cancel_selecting_for(1);
    assert_eq!(store.selecting_stream(), Some(2));
    store.cancel_selecting_for(2);
    assert_eq!(store.selecting_stream(), None);

    let sel = FinishedSelection {
        polygon_uv: vec![[0.1, 0.1], [0.5, 0.1], [0.5, 0.5]],
        bounds_uv: [0.1, 0.1, 0.5, 0.5],
    };
    let _req = store.prepare_request(1, sel, Pose::IDENTITY, 0.5);
    assert_eq!(store.notice_for_stream(1).map(|n| n.text), Some("Cutting screenshot...".to_string()));
    store.on_disconnect();
    let lost = store.notice_for_stream(1).expect("disconnect notice");
    assert!(lost.text.contains("Connection lost"), "{lost:?}");
}

#[test]
fn concentric_overlay_preserves_angle() {
    let (w, r) = overlay_geometry(3.0, Some(1.5), 0.006);
    let r = r.expect("curved inner radius");
    assert!((r - 1.494).abs() < 1e-5);
    // Angular span w / r equals original 3.0 / 1.5 = 2.0 rad.
    assert!((w / r - 2.0).abs() < 1e-5);
}

#[test]
fn record_crop_selection_normalizes_rectangle_and_exits_overlay_without_spawning_piece() {
    let mut draft = SelectionDraft { mode: ShapeMode::RecordCrop, ..Default::default() };
    draft.begin([0.75, 0.8]);
    draft.drag([0.25, 0.2]);
    let finished = draft.finish().expect("valid crop rectangle");
    assert_eq!(finished.bounds_uv, [0.25, 0.2, 0.75, 0.8]);

    let store = CutoutStore::new();
    store.start_selecting(1);
    store.finish_crop_record(1);
    assert_eq!(store.selecting_stream(), None);
    assert!(store.visible_ids().is_empty(), "crop recording must not spawn a floating cutout");
    assert!(store.notice_for_stream(1).is_some_and(|n| n.text.contains("Recording crop")));
}
