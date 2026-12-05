use crate::{status::{self, Health, Status}, Options};
use std::{fs::File, time::Duration};
use tao::{event::{Event, StartCause}, event_loop::{ControlFlow, EventLoopBuilder}};
use tray_icon::{menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem}, Icon, TrayIcon, TrayIconBuilder};

enum Message {
    Menu(MenuEvent),
    Status(Status),
}

struct Desktop {
    tray_icon: TrayIcon,
    name: MenuItem,
    health: MenuItem,
    open_local: MenuItem,
    open_hq: MenuItem,
    quit: MenuItem,
    state: Status,
}

fn icon(health: Health) -> Icon {
    let color = match health {
        Health::Offline => [105, 116, 131, 255],
        Health::Disconnected | Health::Unverified => [189, 112, 10, 255],
        Health::Connected | Health::Headquarters => [0, 128, 89, 255],
    };
    let mut pixels = Vec::with_capacity(20 * 20 * 4);
    for y in 0_i32..20 {
        for x in 0_i32..20 {
            let dx = 2 * x - 19;
            let dy = 2 * y - 19;
            let pixel = if dx * dx + dy * dy > 342 {
                [0, 0, 0, 0]
            } else if (6..=13).contains(&x) && (6..=13).contains(&y)
                && (y <= 7 || x <= 7 || x >= 12)
            {
                [255, 255, 255, 255]
            } else {
                color
            };
            pixels.extend(pixel);
        }
    }
    Icon::from_rgba(pixels, 20, 20).expect("20 by 20 RGBA icon")
}

fn label(health: Health) -> &'static str {
    match health {
        Health::Offline => "本机服务未响应",
        Health::Unverified => "总堂连接尚未核实",
        Health::Disconnected => "本机运行中 · 总堂未连通",
        Health::Connected => "总堂已连通",
        Health::Headquarters => "总堂服务运行中",
    }
}

impl Desktop {
    fn new(state: Status) -> Result<Self, Box<dyn std::error::Error>> {
        let menu = Menu::new();
        let name = MenuItem::new("一堂", false, None);
        let health = MenuItem::new("正在读取状态", false, None);
        let open_local = MenuItem::new("打开本堂管理页", false, None);
        let open_hq = MenuItem::new("打开总堂管理页", false, None);
        let quit = MenuItem::new("退出托盘", true, None);
        menu.append_items(&[&name, &health, &PredefinedMenuItem::separator(), &open_local, &open_hq,
            &PredefinedMenuItem::separator(), &quit])?;
        let tray = TrayIconBuilder::new().with_menu(Box::new(menu))
            .with_icon(icon(state.health)).with_tooltip("一堂").build()?;
        Ok(Self { tray_icon: tray, name, health, open_local, open_hq, quit, state })
    }

    fn update(&mut self, mut next: Status) {
        if next.health == Health::Offline {
            next.hq_url = next.hq_url.or_else(|| self.state.hq_url.clone());
        }
        let name = next.number.as_ref().map_or_else(|| next.name.clone(), |n| format!("{n} · {}", next.name));
        self.name.set_text(&name);
        self.health.set_text(label(next.health));
        self.open_local.set_enabled(next.local_url.is_some());
        self.open_hq.set_enabled(next.hq_url.is_some() && next.hq_url != next.local_url);
        if next.health != self.state.health {
            let _ = self.tray_icon.set_icon(Some(icon(next.health)));
        }
        let _ = self.tray_icon.set_tooltip(Some(format!("{} · {}", name, label(next.health))));
        self.state = next;
    }

    fn on_menu(&self, event: MenuEvent) -> bool {
        if event.id == *self.quit.id() {
            return true;
        }
        let address = if event.id == *self.open_local.id() {
            self.state.local_url.as_ref()
        } else if event.id == *self.open_hq.id() {
            self.state.hq_url.as_ref()
        } else {
            None
        };
        if let Some(address) = address {
            let _ = open::that_detached(address);
        }
        false
    }
}

pub fn run(options: Options, instance: File) -> Result<(), Box<dyn std::error::Error>> {
    let mut loop_builder = EventLoopBuilder::<Message>::with_user_event();
    let event_loop = loop_builder.build();
    #[cfg(target_os = "macos")]
    let event_loop = {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        let mut event_loop = event_loop;
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
        event_loop
    };
    let proxy = event_loop.create_proxy();
    let menu = proxy.clone();
    MenuEvent::set_event_handler(Some(move |event| { let _ = menu.send_event(Message::Menu(event)); }));
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let initial = Status::offline(options.number.as_deref());
    let mut desktop = None;
    std::thread::spawn(move || runtime.block_on(async {
        let client = match status::client() {
            Ok(client) => client,
            Err(_) => return,
        };
        loop {
            let state = status::read(&client, &options.root, options.number.as_deref()).await;
            if proxy.send_event(Message::Status(state)).is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_secs(8)).await;
        }
    }));
    event_loop.run(move |event, _, flow| {
        let _keep_instance = &instance;
        *flow = ControlFlow::Wait;
        match event {
            Event::NewEvents(StartCause::Init) => match Desktop::new(initial.clone()) {
                Ok(tray) => desktop = Some(tray),
                Err(error) => {
                    eprintln!("无法打开一堂托盘：{error}");
                    *flow = ControlFlow::ExitWithCode(1);
                }
            },
            Event::UserEvent(Message::Status(state)) => {
                if let Some(tray) = &mut desktop { tray.update(state); }
            }
            Event::UserEvent(Message::Menu(event)) => {
                if desktop.as_ref().is_some_and(|tray| tray.on_menu(event)) {
                    desktop.take();
                    *flow = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    })
}
