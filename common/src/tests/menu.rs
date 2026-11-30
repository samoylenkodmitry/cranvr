use super::*;

fn sample() -> Page {
    Page {
        id: "stream".into(),
        title: "Stream".into(),
        short: "Stream".into(),
        listed: true,
        items: vec![
            Item::Heading { text: "Picture".into() },
            Item::Choice(Choice {
                id: "fps".into(),
                label: "Refresh rate".into(),
                options: vec![Opt::new("90", "90 Hz"), Opt::new("120", "120 Hz")],
                value: "120".into(),
                restarts: true,
                ..Default::default()
            }),
            Item::Toggle(Toggle { id: "game_audio".into(), label: "Game sound".into(), on: true, ..Default::default() }),
            Item::Field(Field {
                id: "game.args".into(),
                subject: Some("C:\\Beat Saber.exe".into()),
                label: "Arguments".into(),
                value: "C:\\Games\\My Mod".into(),
                ..Default::default()
            }),
            Item::Field(Field { id: "wine.env".into(), label: "Environment".into(), ..Default::default() }),
            Item::Text { text: "Steam is running".into(), tone: Tone::Good },
            Item::Buttons(Buttons {
                title: "Beat Saber".into(),
                buttons: vec![
                    Button::run("Play", "game.play").of("C:\\Beat Saber.exe").styled(Style::Primary).running("Starting...", true),
                    Button::open("Options", "game:C:\\Beat Saber.exe"),
                ],
                ..Default::default()
            }),
        ],
    }
}

#[test]
fn a_page_goes_through_json_unchanged() {
    let page = sample();
    let text = serde_json::to_string(&page).unwrap();
    assert_eq!(serde_json::from_str::<Page>(&text).unwrap(), page);
    // Empty hints and false flags stay out of the text, which the host sends with every change
    assert!(!text.contains("hint") && !text.contains("\"busy\":false"), "{text}");
    assert!(text.contains("\"kind\":\"field\""), "{text}");
}

#[test]
fn an_item_is_found_by_its_id_and_its_game() {
    let page = sample();
    assert_eq!(page.find("fps", None).and_then(Item::value), Some("120"));
    assert_eq!(page.find("game_audio", None).and_then(Item::value), Some(ON));
    assert_eq!(page.find("game.args", Some("C:\\Beat Saber.exe")).and_then(Item::value), Some("C:\\Games\\My Mod"));
    assert_eq!(page.find("wine.env", None).and_then(Item::value), Some(""));
    assert!(page.find("game.args", None).is_none());
    let play = page.find("game.play", Some("C:\\Beat Saber.exe")).and_then(|item| item.button("game.play", Some("C:\\Beat Saber.exe")));
    assert_eq!(play.map(Button::words), Some("Starting..."));
    // A per-game item needs its game
    assert!(page.find("game.play", None).is_none());
}

#[test]
fn drop_hint_clears_field_hint() {
    let mut item = Item::Field(Field { id: "wine.env".into(), label: "Environment".into(), hint: "NAME=value".into(), ..Default::default() });
    item.drop_hint();
    assert!(matches!(item, Item::Field(field) if field.hint.is_empty()));
}

#[test]
fn a_request_reads_back_from_its_json_and_from_the_hosts_status_line() {
    for request in [
        Request::set("fps", "90"),
        Request::set("game.openvr", "steamvr").of("C:\\a.exe"),
        Request::set("game.args", "C:\\Games\\My Mod").of("C:\\a.exe"),
        Request::run("steam.open"),
        Request::run("game.play").of("C:\\a.exe"),
    ] {
        assert_eq!(Request::from_json(&request.to_json()), Some(request.clone()));
        let mut line = request.to_json();
        line["type"] = "vr_request".into();
        assert_eq!(Request::from_json(&line), Some(request));
    }
    assert_eq!(Request::from_json(&json!({"action": "set", "id": "fps"})), None, "a change needs its value");
    assert_eq!(Request::from_json(&json!({"action": "play", "game": "Beat Saber"})), None, "the old requests are gone");
    assert_eq!(Button::open("Options", "game:x").press.request(), None);
}
