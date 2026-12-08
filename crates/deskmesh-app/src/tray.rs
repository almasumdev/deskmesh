//! The tray icon and its menu. One click opens the tray panel; the menu, on a
//! right click, is a fallback with the same choices.

/// Where the tray icon is on the screen, in physical pixels: left, top, width
/// and height. Unknown where the desktop doesn't say.
pub type IconSpot = Option<(f64, f64, f64, f64)>;

/// What someone chose from the tray.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TrayAction {
    /// The icon was clicked: show the panel beside it, or hide it.
    Panel(IconSpot),
    Open,
    ToggleSharing,
    Update,
    Quit,
}

/// The icon: three connected dots, as RGBA pixels. Windows and Linux show the
/// color as is; macOS uses only the alpha.
fn icon_pixels() -> (Vec<u8>, u32) {
    const SIZE: usize = 44;
    let nodes = [(22.0_f32, 8.0_f32), (7.0, 36.0), (37.0, 36.0)];
    let segment = |p: (f32, f32), a: (f32, f32), b: (f32, f32)| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
    };
    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let p = (x as f32 + 0.5, y as f32 + 0.5);
            let near_node = nodes.iter().any(|n| (p.0 - n.0).hypot(p.1 - n.1) < 6.5);
            let near_line = segment(p, nodes[0], nodes[1]) < 1.6
                || segment(p, nodes[1], nodes[2]) < 1.6
                || segment(p, nodes[2], nodes[0]) < 1.6;
            if near_node || near_line {
                let at = (y * SIZE + x) * 4;
                rgba[at..at + 4].copy_from_slice(&[0x6E, 0x93, 0xF5, 0xFF]);
            }
        }
    }
    (rgba, SIZE as u32)
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::cell::Cell;
    use std::sync::Arc;

    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem};
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    use super::{TrayAction, icon_pixels};

    pub struct Tray {
        _icon: TrayIcon,
        menu: Menu,
        status: MenuItem,
        sharing: CheckMenuItem,
        update: MenuItem,
        update_shown: Cell<bool>,
    }

    impl Tray {
        /// Has to run once the event loop is running. None if there is no tray.
        pub fn start(
            on_action: impl Fn(TrayAction) + Send + Sync + 'static,
            _menu_on_click: bool,
        ) -> Option<Self> {
            let status = MenuItem::new("DeskMesh", false, None);
            let open = MenuItem::new("Open DeskMesh…", true, None);
            let sharing = CheckMenuItem::new("Share keyboard and mouse", true, true, None);
            let quit = MenuItem::new("Quit", true, None);
            let update = MenuItem::new("", true, None);
            let menu = Menu::new();
            menu.append_items(&[&status, &open, &sharing, &quit]).ok()?;
            let (rgba, size) = icon_pixels();
            let image = Icon::from_rgba(rgba, size, size).ok()?;
            let builder = TrayIconBuilder::new()
                .with_menu(Box::new(menu.clone()))
                .with_menu_on_left_click(false)
                .with_tooltip("DeskMesh");
            // macOS tints a template icon to match the menu bar.
            #[cfg(target_os = "macos")]
            let builder = builder.with_icon_templated(image);
            #[cfg(not(target_os = "macos"))]
            let builder = builder.with_icon(image);
            let icon = builder.build().ok()?;
            let (open, toggle, get_update, quit) = (
                open.id().clone(),
                sharing.id().clone(),
                update.id().clone(),
                quit.id().clone(),
            );
            let on_action: Arc<dyn Fn(TrayAction) + Send + Sync> = Arc::new(on_action);
            let on_click = Arc::clone(&on_action);
            TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    rect,
                    ..
                } = event
                {
                    on_click(TrayAction::Panel(Some((
                        rect.position.x,
                        rect.position.y,
                        f64::from(rect.size.width),
                        f64::from(rect.size.height),
                    ))));
                }
            }));
            MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
                if event.id == open {
                    on_action(TrayAction::Open);
                } else if event.id == toggle {
                    on_action(TrayAction::ToggleSharing);
                } else if event.id == get_update {
                    on_action(TrayAction::Update);
                } else if event.id == quit {
                    on_action(TrayAction::Quit);
                }
            }));
            Some(Self {
                _icon: icon,
                menu,
                status,
                sharing,
                update,
                update_shown: Cell::new(false),
            })
        }

        /// The computers are only listed in the panel here.
        pub fn update(
            &self,
            status: String,
            sharing: bool,
            update: String,
            _computers: Vec<String>,
        ) {
            self.status.set_text(status);
            self.sharing.set_checked(sharing);
            let wanted = !update.is_empty();
            if wanted {
                self.update.set_text(update);
            }
            if wanted != self.update_shown.get() {
                self.update_shown.set(wanted);
                if wanted {
                    let _ = self.menu.insert(&self.update, 1);
                } else {
                    let _ = self.menu.remove(&self.update);
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::cell::RefCell;
    use std::sync::Arc;

    use ksni::blocking::{Handle, TrayMethods};
    use ksni::menu::{CheckmarkItem, StandardItem};
    use ksni::{Icon, MenuItem};

    use super::{TrayAction, icon_pixels};

    /// What the menu shows.
    #[derive(Clone, Default, PartialEq)]
    struct Shown {
        status: String,
        sharing: bool,
        update: String,
        computers: Vec<String>,
    }

    /// The icon. With `MENU` true, one click opens the menu, for when the panel
    /// can't be shown beside the icon.
    struct Item<const MENU: bool> {
        shown: Shown,
        on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
        icon: Icon,
    }

    fn action<const MENU: bool>(action: TrayAction) -> Box<dyn Fn(&mut Item<MENU>) + Send + Sync> {
        Box::new(move |item: &mut Item<MENU>| (item.on_action)(action))
    }

    impl<const MENU: bool> ksni::Tray for Item<MENU> {
        const MENU_ON_ACTIVATE: bool = MENU;

        fn id(&self) -> String {
            "deskmesh".to_string()
        }

        fn title(&self) -> String {
            "DeskMesh".to_string()
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            vec![self.icon.clone()]
        }

        fn activate(&mut self, x: i32, y: i32) {
            // Some desktops don't say where the icon is.
            let spot = (x != 0 || y != 0).then(|| (f64::from(x), f64::from(y), 1.0, 1.0));
            (self.on_action)(TrayAction::Panel(spot));
        }

        /// The panel's contents, as far as a menu can show them: no switch, so
        /// sharing has a checkmark, and the computers can't be clicked.
        fn menu(&self) -> Vec<MenuItem<Self>> {
            let shown = &self.shown;
            let mut menu: Vec<MenuItem<Self>> = vec![
                StandardItem {
                    label: shown.status.clone(),
                    enabled: false,
                    ..StandardItem::default()
                }
                .into(),
                CheckmarkItem {
                    label: "Share keyboard and mouse".to_string(),
                    checked: shown.sharing,
                    activate: action(TrayAction::ToggleSharing),
                    ..CheckmarkItem::default()
                }
                .into(),
            ];
            menu.extend(shown.computers.iter().map(|computer| {
                StandardItem {
                    label: computer.clone(),
                    enabled: false,
                    ..StandardItem::default()
                }
                .into()
            }));
            if !shown.update.is_empty() {
                menu.push(
                    StandardItem {
                        label: shown.update.clone(),
                        activate: action(TrayAction::Update),
                        ..StandardItem::default()
                    }
                    .into(),
                );
            }
            menu.extend([
                StandardItem {
                    label: "Open DeskMesh…".to_string(),
                    activate: action(TrayAction::Open),
                    ..StandardItem::default()
                }
                .into(),
                StandardItem {
                    label: "Quit".to_string(),
                    activate: action(TrayAction::Quit),
                    ..StandardItem::default()
                }
                .into(),
            ]);
            menu
        }
    }

    enum Running {
        Panel(Handle<Item<false>>),
        Menu(Handle<Item<true>>),
    }

    pub struct Tray {
        running: RefCell<Running>,
        shown: RefCell<Shown>,
        on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
        icon: Icon,
    }

    impl Tray {
        /// None if this desktop has no tray to put an icon in. With
        /// `menu_on_click`, one click opens the menu instead of the panel.
        pub fn start(
            on_action: impl Fn(TrayAction) + Send + Sync + 'static,
            menu_on_click: bool,
        ) -> Option<Self> {
            let (rgba, size) = icon_pixels();
            // The tray wants ARGB.
            let mut data = rgba;
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.rotate_right(1);
            }
            let icon = Icon {
                width: size as i32,
                height: size as i32,
                data,
            };
            let on_action: Arc<dyn Fn(TrayAction) + Send + Sync> = Arc::new(on_action);
            let shown = Shown {
                status: "DeskMesh".to_string(),
                sharing: true,
                ..Shown::default()
            };
            let running = spawn(menu_on_click, &shown, &on_action, &icon)?;
            Some(Self {
                running: RefCell::new(running),
                shown: RefCell::new(shown),
                on_action,
                icon,
            })
        }

        /// From now on one click opens the menu, as the panel can't be shown.
        pub fn use_menu_on_click(&self) {
            if matches!(*self.running.borrow(), Running::Menu(_)) {
                return;
            }
            let shown = self.shown.borrow().clone();
            if let Some(menu) = spawn(true, &shown, &self.on_action, &self.icon) {
                let old = self.running.replace(menu);
                if let Running::Panel(handle) = old {
                    let _ = handle.shutdown();
                }
            }
        }

        pub fn update(
            &self,
            status: String,
            sharing: bool,
            update: String,
            computers: Vec<String>,
        ) {
            // This runs every second, and sending a menu to the desktop isn't free.
            let next = Shown {
                status,
                sharing,
                update,
                computers,
            };
            if *self.shown.borrow() == next {
                return;
            }
            self.shown.replace(next.clone());
            match &*self.running.borrow() {
                Running::Panel(handle) => {
                    handle.update(move |item| item.shown = next);
                }
                Running::Menu(handle) => {
                    handle.update(move |item| item.shown = next);
                }
            }
        }
    }

    fn spawn(
        menu_on_click: bool,
        shown: &Shown,
        on_action: &Arc<dyn Fn(TrayAction) + Send + Sync>,
        icon: &Icon,
    ) -> Option<Running> {
        Some(if menu_on_click {
            Running::Menu(
                Item::<true> {
                    shown: shown.clone(),
                    on_action: Arc::clone(on_action),
                    icon: icon.clone(),
                }
                .spawn()
                .ok()?,
            )
        } else {
            Running::Panel(
                Item::<false> {
                    shown: shown.clone(),
                    on_action: Arc::clone(on_action),
                    icon: icon.clone(),
                }
                .spawn()
                .ok()?,
            )
        })
    }
}

pub use imp::Tray;
