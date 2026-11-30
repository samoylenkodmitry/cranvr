//! A game's skybox override through the runtime link: wire protocol (`BASALT_MSG_SKYBOX`),
//! face slice lookup, clear and disconnect behavior.

use super::*;

fn message(kind: u16, payload: &[u8]) -> Vec<u8> {
    let mut m = (2 + payload.len() as u32).to_le_bytes().to_vec();
    m.extend_from_slice(&kind.to_le_bytes());
    m.extend_from_slice(payload);
    m
}

fn skybox_msg(swapchain: u64, layout: u32, first_image: u32) -> Vec<u8> {
    let mut p = swapchain.to_le_bytes().to_vec();
    p.extend_from_slice(&layout.to_le_bytes());
    p.extend_from_slice(&first_image.to_le_bytes());
    message(msg::SKYBOX, &p)
}

fn connect(link: &RuntimeLink) -> TcpStream {
    let text = fs::read_to_string(link.control_file()).unwrap();
    let fields: Vec<&str> = text.split_whitespace().collect();
    let mut runtime = TcpStream::connect(("127.0.0.1", fields[0].parse::<u16>().unwrap())).unwrap();
    let mut hello = PROTOCOL_VERSION.to_le_bytes().to_vec();
    hello.extend_from_slice(fields[1].as_bytes());
    hello.extend_from_slice(&7u64.to_le_bytes());
    hello.extend_from_slice(&0u16.to_le_bytes());
    runtime.write_all(&message(msg::HELLO, &hello)).unwrap();
    assert_eq!(read_message(&mut runtime).unwrap().0, msg::HELLO_ACK);
    for _ in 0..2 {
        assert_eq!(read_message(&mut runtime).unwrap().0, msg::INTERACTION_PROFILE);
    }
    runtime
}

fn next_event(events: &mpsc::Receiver<GameEvent>) -> GameEvent {
    events.recv_timeout(Duration::from_secs(2)).expect("game event")
}

#[test]
fn skybox_messages_deliver_layouts_and_clear_in_order() {
    let dir = std::env::temp_dir().join(format!("cranvr-skybox-link-test-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let (link, events) = RuntimeLink::start(&dir.join("control.txt"), (1600, 1700), 120, |_| (), |_| ()).unwrap();
    let mut runtime = connect(&link);
    assert!(matches!(next_event(&events), GameEvent::Connected { .. }));

    // Cube layout (3), equirect (1), stereo equirect (2), unknown (99 -> ignored), clear (0)
    runtime.write_all(&skybox_msg(42, 3, 0)).unwrap();
    runtime.write_all(&skybox_msg(43, 1, 2)).unwrap();
    runtime.write_all(&skybox_msg(44, 2, 0)).unwrap();
    runtime.write_all(&skybox_msg(45, 99, 0)).unwrap();
    runtime.write_all(&skybox_msg(0, 0, 0)).unwrap();

    match next_event(&events) {
        GameEvent::Skybox(Some(sky)) => assert_eq!(
            sky,
            GameSkybox { swapchain: 42, layout: SkyboxLayout::Cube, first_image: 0 }
        ),
        other => panic!("expected Cube skybox, got {:?}", std::mem::discriminant(&other)),
    }
    match next_event(&events) {
        GameEvent::Skybox(Some(sky)) => assert_eq!(
            sky,
            GameSkybox { swapchain: 43, layout: SkyboxLayout::Equirect, first_image: 2 }
        ),
        other => panic!("expected Equirect skybox, got {:?}", std::mem::discriminant(&other)),
    }
    match next_event(&events) {
        GameEvent::Skybox(Some(sky)) => assert_eq!(
            sky,
            GameSkybox { swapchain: 44, layout: SkyboxLayout::EquirectStereo, first_image: 0 }
        ),
        other => panic!("expected EquirectStereo skybox, got {:?}", std::mem::discriminant(&other)),
    }
    // Layout 99 was ignored, so the very next event is the clear (0).
    assert!(matches!(next_event(&events), GameEvent::Skybox(None)));
    assert!(link.is_connected(), "link stays up after skybox messages");
}

#[test]
fn swapchains_slice_bounds_checks_first_and_count() {
    let mut swapchains = Swapchains::default();
    let images: Vec<PixelBuffer> = (0..6).map(|_| PixelBuffer::new_bgra(8, 8).unwrap()).collect();
    swapchains.insert(7, images);
    assert_eq!(swapchains.slice(7, 0, 6).map(<[PixelBuffer]>::len), Some(6));
    assert_eq!(swapchains.slice(7, 4, 2).map(<[PixelBuffer]>::len), Some(2));
    assert!(swapchains.slice(7, 5, 2).is_none());
    assert!(swapchains.slice(7, u32::MAX, 1).is_none());
    assert!(swapchains.slice(9, 0, 1).is_none());
}
