//! Shared Cranpose styling constants, primitives, and `cranvr_common::menu` item widgets.

use cranpose::prelude::*;
use cranpose::text::{FontWeight, TextUnit};
use cranpose::widgets::{FlowRow, FlowSpec};
use cranvr_common::menu::{self, Item, Page, Press, Style, Tone};
use std::rc::Rc;

pub const BUTTON: (u8, u8, u8) = (52, 58, 70);
pub const SELECTED: (u8, u8, u8) = (38, 98, 190);
pub const PRIMARY: (u8, u8, u8) = (30, 130, 80);
pub const DANGER: (u8, u8, u8) = (150, 60, 60);

/// What a control shows while the pointer rests on it and while a press holds it.
pub const INDICATION: Indication =
    Indication::overlay(Color(1.0, 1.0, 1.0, 0.12), Color(1.0, 1.0, 1.0, 0.3));

pub fn sized(size: f32, bold: bool) -> TextStyle {
    TextStyle {
        span_style: SpanStyle {
            font_size: TextUnit::Sp(size),
            font_weight: bold.then_some(FontWeight::BOLD),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub fn dim_style() -> TextStyle {
    colored(130, 136, 148)
}

pub fn colored(r: u8, g: u8, b: u8) -> TextStyle {
    TextStyle {
        span_style: SpanStyle {
            color: Some(Color::from_rgb_u8(r, g, b)),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub fn tone_style(tone: Tone) -> TextStyle {
    match tone {
        Tone::Normal => TextStyle::default(),
        Tone::Muted => dim_style(),
        Tone::Good => colored(110, 200, 140),
        Tone::Warn => colored(240, 170, 90),
    }
}

pub fn flow() -> FlowSpec {
    FlowSpec::new()
        .main_axis_spacing(8.0)
        .cross_axis_spacing(8.0)
}

#[composable]
pub fn Label(text: String) {
    Text(text, Modifier::empty(), TextStyle::default());
}

#[composable]
pub fn Hint(text: String) {
    Text(text, Modifier::empty(), dim_style());
}

#[composable]
pub fn Heading(text: String) {
    Text(text, Modifier::empty(), sized(18.0, true));
}

#[composable]
pub fn ColoredHeading(text: String, r: u8, g: u8, b: u8) {
    let mut style = sized(18.0, true);
    style.span_style.color = Some(Color::from_rgb_u8(r, g, b));
    Text(text, Modifier::empty(), style);
}

#[composable]
pub fn Action(label: String, on_click: impl Fn() + 'static) {
    Styled(label, BUTTON, on_click);
}

#[composable]
pub fn Primary(label: String, on_click: impl Fn() + 'static) {
    Styled(label, PRIMARY, on_click);
}

/// A button; a selected one has a blue background.
#[composable]
pub fn Choice(label: String, selected: bool, on_click: impl Fn() + 'static) {
    Styled(label, if selected { SELECTED } else { BUTTON }, on_click);
}

#[composable]
pub fn Styled(label: String, color: (u8, u8, u8), on_click: impl Fn() + 'static) {
    Button(
        Modifier::empty()
            .rounded_corners(8.0)
            .background(Color::from_rgb_u8(color.0, color.1, color.2))
            .height_in(36.0, f32::INFINITY)
            .padding(8.0),
        ButtonSpec::default(),
        on_click,
        move || {
            Text(label.clone(), Modifier::empty(), TextStyle::default());
        },
    );
}

/// A rounded panel around a group of rows.
#[composable]
pub fn Card(content: impl FnMut() + 'static) {
    Column(
        Modifier::empty()
            .fill_max_width()
            .rounded_corners(12.0)
            .background(Color::from_rgb_u8(34, 38, 47))
            .padding(16.0),
        ColumnSpec::default().vertical_arrangement(LinearArrangement::SpacedBy(10.0)),
        content,
    );
}

/// Platform callbacks for applying `cranvr_common::menu::Request` actions and page navigation.
#[derive(Clone)]
pub struct MenuCallbacks {
    on_request: Rc<dyn Fn(menu::Request)>,
    on_open_page: Rc<dyn Fn(String)>,
}

impl MenuCallbacks {
    pub fn new(
        on_request: impl Fn(menu::Request) + 'static,
        on_open_page: impl Fn(String) + 'static,
    ) -> Self {
        Self {
            on_request: Rc::new(on_request),
            on_open_page: Rc::new(on_open_page),
        }
    }

    pub fn request(&self, req: menu::Request) {
        (self.on_request)(req);
    }

    pub fn open_page(&self, page: String) {
        (self.on_open_page)(page);
    }
}

impl PartialEq for MenuCallbacks {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.on_request, &other.on_request)
            && Rc::ptr_eq(&self.on_open_page, &other.on_open_page)
    }
}

/// Renders a list of `cranvr_common::menu::Item` entries with platform-supplied callbacks.
#[composable]
pub fn PageItems(items: Vec<Item>, callbacks: MenuCallbacks) {
    for item in items {
        ItemView(item, callbacks.clone());
    }
}

/// Renders one `cranvr_common::menu::Page` inside a `Card` with its title heading.
#[composable]
pub fn MenuPageCard(page: Page, callbacks: MenuCallbacks) {
    let title = page.title;
    let items = page.items;
    Card(move || {
        if !title.is_empty() {
            Heading(title.clone());
        }
        PageItems(items.clone(), callbacks.clone());
    });
}

/// Renders one `cranvr_common::menu::Item` (heading, text, choice row, toggle, text field, or button row).
#[composable]
pub fn ItemView(item: Item, callbacks: MenuCallbacks) {
    match item {
        Item::Heading { text } => Heading(text),
        Item::Text { text, tone } => {
            Text(text, Modifier::empty(), tone_style(tone));
        }
        Item::Choice(choice) => {
            let hint = choice.hint.clone();
            FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
                Text(
                    choice.label.clone(),
                    Modifier::empty().padding(8.0),
                    TextStyle::default(),
                );
                for option in choice.options.clone() {
                    let request = menu::Request::Set {
                        id: choice.id.clone(),
                        subject: choice.subject.clone(),
                        value: option.value.clone(),
                    };
                    let cb = callbacks.clone();
                    Choice(
                        option.label.clone(),
                        option.value == choice.value,
                        move || cb.request(request.clone()),
                    );
                }
            });
            if !hint.is_empty() {
                Hint(hint);
            }
        }
        Item::Toggle(toggle) => {
            let hint = toggle.hint.clone();
            FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
                let value = if toggle.on { menu::OFF } else { menu::ON };
                let request = menu::Request::Set {
                    id: toggle.id.clone(),
                    subject: toggle.subject.clone(),
                    value: value.into(),
                };
                let cb = callbacks.clone();
                Choice(toggle.label.clone(), toggle.on, move || {
                    cb.request(request.clone())
                });
            });
            if !hint.is_empty() {
                Hint(hint);
            }
        }
        Item::Field(field) => {
            let key = (field.id.clone(), field.subject.clone(), field.value.clone());
            let state = cranpose_core::remember(|| TextFieldState::new(&field.value))
                .with(|state| *state);
            let synced = rememberMutableStateOf(|| key.clone());
            if synced.get_non_reactive() != key {
                let value = field.value.clone();
                state.edit(|buffer| {
                    buffer.clear();
                    buffer.insert(&value);
                });
                synced.set(key);
            }
            let hint = field.hint.clone();
            let label = field.label.clone();
            let id = field.id.clone();
            let subject = field.subject.clone();
            FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
                Text(
                    label.clone(),
                    Modifier::empty().width(170.0).padding(8.0),
                    TextStyle::default(),
                );
                BasicTextField(
                    state,
                    Modifier::empty()
                        .width(420.0)
                        .rounded_corners(8.0)
                        .background(Color::from_rgb_u8(BUTTON.0, BUTTON.1, BUTTON.2))
                        .padding(8.0)
                        .content_description(label.clone()),
                    TextStyle::default(),
                );
                let (id, subject) = (id.clone(), subject.clone());
                let cb = callbacks.clone();
                Primary("Save".into(), move || {
                    let value = state.text().trim().to_owned();
                    synced.set((id.clone(), subject.clone(), value.clone()));
                    cb.request(menu::Request::Set {
                        id: id.clone(),
                        subject: subject.clone(),
                        value,
                    });
                });
            });
            if !hint.is_empty() {
                Hint(hint);
            }
        }
        Item::Buttons(row) => {
            let hint = row.hint.clone();
            FlowRow(Modifier::empty().fill_max_width(), flow(), move || {
                if !row.title.is_empty() {
                    Text(
                        row.title.clone(),
                        Modifier::empty().padding(8.0),
                        TextStyle::default(),
                    );
                }
                for button in row.buttons.clone() {
                    let color = match button.style {
                        Style::Normal => BUTTON,
                        Style::Primary => PRIMARY,
                        Style::Danger => DANGER,
                    };
                    let press_of = button.press.clone();
                    let ignore = button.busy
                        || (button.label == "Playing"
                            && matches!(&press_of, Press::Run { id, .. } if id == "game.play"));
                    let cb = callbacks.clone();
                    Styled(button.words().to_string(), color, move || {
                        if ignore {
                            return;
                        }
                        match &press_of {
                            Press::Run { .. } => {
                                if let Some(request) = press_of.request() {
                                    cb.request(request);
                                }
                            }
                            Press::Open { page } => cb.open_page(page.clone()),
                        }
                    });
                }
                if !row.detail.is_empty() {
                    Text(row.detail.clone(), Modifier::empty().padding(8.0), dim_style());
                }
            });
            if !hint.is_empty() {
                Hint(hint);
            }
        }
    }
}
