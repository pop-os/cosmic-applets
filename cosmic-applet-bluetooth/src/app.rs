// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

use cosmic::{
    app,
    applet::token::subscription::{TokenRequest, TokenUpdate, activation_token_subscription},
    cctk::sctk::reexports::calloop,
    iced::{stream, task},
    surface,
    widget::toggler,
};

use cosmic::{
    Element, Task,
    applet::{menu_button, padded_control},
    cosmic_theme::Spacing,
    iced::core::window,
    iced::{
        self, Alignment, Length, Subscription,
        platform_specific::shell::wayland::commands::popup::destroy_popup,
        widget::{Column, column, container, row},
    },
    theme,
    widget::{button, divider, icon, indeterminate_circular, scrollable, text},
};
use cosmic_bluez_zbus::agent1;
use cosmic_settings_bluetooth_subscription::{
    Active, Adapter, Device, Event, agent, change_adapter_status, connect_device,
    disconnect_device, is_paired, start_discovery, stop_discovery, subscription,
};
use futures::{
    SinkExt, Stream, StreamExt,
    channel::{mpsc, oneshot},
};
use std::{collections::HashMap, pin::pin, sync::Arc};
use zbus::OwnedObjectPath;

use crate::{config, fl};

#[inline]
pub fn run() -> cosmic::iced::Result {
    cosmic::applet::run::<CosmicBluetoothApplet>(())
}

#[derive(Default)]
struct CosmicBluetoothApplet {
    core: cosmic::app::Core,
    popup: Option<window::Id>,
    connection: Option<zbus::Connection>,
    adapters: HashMap<OwnedObjectPath, Adapter>,
    devices: HashMap<OwnedObjectPath, Device>,
    connecting: HashMap<OwnedObjectPath, task::Handle>,
    // UI state
    show_visible_devices: bool,
    request_confirmation: Option<(OwnedObjectPath, u32, oneshot::Sender<bool>)>,
    token_tx: Option<calloop::channel::Sender<TokenRequest>>,
}

impl CosmicBluetoothApplet {
    fn bluetooth_enabled(&self) -> bool {
        self.adapters
            .values()
            .any(|adapter| matches!(adapter.enabled, Active::Enabled | Active::Enabling))
    }

    fn discovery(&self, start: bool) -> app::Task<Message> {
        let Some(connection) = self.connection.as_ref() else {
            return Task::none();
        };

        Task::batch(
            self.adapters
                .iter()
                .filter(|(_, adapter)| adapter.enabled == Active::Enabled)
                .map(|(path, _)| {
                    let (connection, path) = (connection.clone(), path.clone());
                    cosmic::task::future(async move {
                        Message::Bluetooth(if start {
                            start_discovery(connection, path).await
                        } else {
                            stop_discovery(connection, path).await
                        })
                    })
                }),
        )
    }

    fn powered(&self, adapter: &OwnedObjectPath) -> app::Task<Message> {
        let Some(connection) = self.connection.as_ref() else {
            return Task::none();
        };

        let reconnect = self
            .devices
            .iter()
            .filter(|(_, device)| {
                device.adapter == *adapter && device.paired && !device.is_connected()
            })
            .map(|(path, _)| {
                let (connection, path) = (connection.clone(), path.clone());
                cosmic::task::future(async move {
                    Message::Bluetooth(connect_device(connection, path).await)
                })
            });

        let discovery = self.popup.is_some().then(|| {
            let (connection, adapter) = (connection.clone(), adapter.clone());
            cosmic::task::future(async move {
                Message::Bluetooth(start_discovery(connection, adapter).await)
            })
        });

        Task::batch(reconnect.chain(discovery))
    }

    fn bluetooth(&mut self, event: Event) -> app::Task<Message> {
        match event {
            Event::SetAdapters(adapters) => {
                self.adapters = adapters;
                if self.popup.is_some() {
                    return self.discovery(true);
                }
            }
            Event::AddedAdapter(path, adapter) => {
                let enabled = adapter.enabled == Active::Enabled;
                self.adapters.insert(path.clone(), adapter);
                if enabled {
                    return self.powered(&path);
                }
            }
            Event::RemovedAdapter(path) => {
                self.adapters.remove(&path);
            }
            Event::UpdatedAdapter(path, updates) => {
                let Some(adapter) = self.adapters.get_mut(&path) else {
                    return Task::none();
                };
                let enabled = adapter.enabled == Active::Enabled;
                adapter.update(updates);
                if !enabled && adapter.enabled == Active::Enabled {
                    return self.powered(&path);
                }
            }
            Event::SetDevices(devices) => {
                self.devices = devices;
            }
            Event::AddedDevice(path, device) => {
                self.devices.insert(path, device);
            }
            Event::RemovedDevice(path) => {
                self.devices.remove(&path);
                self.connecting.remove(&path);
            }
            Event::UpdatedDevice(path, updates) => {
                if let Some(device) = self.devices.get_mut(&path) {
                    device.update(updates);
                }
            }
            Event::DeviceFailed(path) => {
                self.connecting.remove(&path);
                if let Some(device) = self.devices.get_mut(&path) {
                    device.enabled = match device.enabled {
                        Active::Enabling => Active::Disabled,
                        Active::Disabling => Active::Enabled,
                        enabled => enabled,
                    };
                }
            }
            Event::Agent(message) => return self.agent(message),
            _ => {}
        }

        Task::none()
    }

    fn agent(&mut self, message: Arc<agent1::Message>) -> app::Task<Message> {
        let Some(message) = Arc::into_inner(message) else {
            return Task::none();
        };

        match message {
            agent1::Message::RequestConfirmation {
                device,
                passkey,
                response,
            } => {
                if let Some((_, _, previous)) = self
                    .request_confirmation
                    .replace((device, passkey, response))
                {
                    _ = previous.send(false);
                }
            }
            agent1::Message::AuthorizeService {
                device, response, ..
            } => {
                let Some(connection) = self.connection.clone() else {
                    return Task::none();
                };
                return cosmic::task::future(async move {
                    _ = response.send(is_paired(connection, device).await);
                    Message::Ignore
                });
            }
            agent1::Message::RequestAuthorization { response, .. } => {
                _ = response.send(false);
            }
            agent1::Message::RequestPasskey { response, .. } => {
                _ = response.send(None);
            }
            agent1::Message::RequestPinCode { response, .. } => {
                _ = response.send(None);
            }
            agent1::Message::Cancel => {
                self.request_confirmation = None;
            }
            _ => {}
        }

        Task::none()
    }
}

#[derive(Debug, Clone)]
enum Message {
    TogglePopup,
    CloseRequested(window::Id),
    ToggleVisibleDevices(bool),
    Ignore,
    Connection(zbus::Connection),
    Bluetooth(Event),
    Connect(OwnedObjectPath),
    Disconnect(OwnedObjectPath),
    CancelConnect(OwnedObjectPath),
    Cancel,
    Confirm,
    Token(TokenUpdate),
    OpenSettings,
    ToggleBluetooth(bool),
    Surface(surface::Action<Message>),
}

impl cosmic::Application for CosmicBluetoothApplet {
    type Message = Message;
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    const APP_ID: &'static str = config::APP_ID;

    fn init(core: cosmic::app::Core, _flags: Self::Flags) -> (Self, app::Task<Self::Message>) {
        (
            Self {
                core,
                token_tx: None,
                ..Default::default()
            },
            Task::none(),
        )
    }

    fn core(&self) -> &cosmic::app::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut cosmic::app::Core {
        &mut self.core
    }

    fn update(&mut self, message: Self::Message) -> app::Task<Self::Message> {
        match message {
            Message::TogglePopup => {
                if let Some(p) = self.popup.take() {
                    return Task::batch([destroy_popup(p), self.discovery(false)]);
                } else {
                    let get_popup_task =
                        cosmic::surface::surface_task(cosmic::surface::action::app_popup(
                            |_| Default::default(),
                            move |app: &mut Self| {
                                let new_id = window::Id::unique();
                                app.popup.replace(new_id);
                                app.core.applet.get_popup_settings(
                                    app.core.main_window_id().unwrap(),
                                    new_id,
                                    None,
                                    None,
                                    None,
                                )
                            },
                            None,
                        ));

                    return Task::batch([get_popup_task, self.discovery(true)]);
                }
            }
            Message::Ignore => {}
            Message::ToggleVisibleDevices(enabled) => {
                self.show_visible_devices = enabled;
            }
            Message::Connection(connection) => {
                self.connection = Some(connection);
            }
            Message::Bluetooth(event) => return self.bluetooth(event),
            Message::Connect(path) => {
                let (Some(connection), Some(device)) =
                    (self.connection.clone(), self.devices.get_mut(&path))
                else {
                    return Task::none();
                };
                device.enabled = Active::Enabling;
                let (task, handle) = cosmic::task::future({
                    let path = path.clone();
                    async move { Message::Bluetooth(connect_device(connection, path).await) }
                })
                .abortable();
                self.connecting.insert(path, handle.abort_on_drop());
                return task;
            }
            Message::Disconnect(path) => {
                let (Some(connection), Some(device)) =
                    (self.connection.clone(), self.devices.get_mut(&path))
                else {
                    return Task::none();
                };
                device.enabled = Active::Disabling;
                return cosmic::task::future(async move {
                    Message::Bluetooth(disconnect_device(connection, path).await)
                });
            }
            Message::CancelConnect(path) => {
                self.connecting.remove(&path);
                if let Some(device) = self.devices.get_mut(&path) {
                    device.enabled = Active::Disabled;
                }
            }
            Message::Cancel => {
                if let Some((_, _, response)) = self.request_confirmation.take() {
                    _ = response.send(false);
                }
            }
            Message::Confirm => {
                if let Some((_, _, response)) = self.request_confirmation.take() {
                    _ = response.send(true);
                }
            }
            Message::CloseRequested(id) => {
                if Some(id) == self.popup.take() {
                    return self.discovery(false);
                }
            }
            Message::OpenSettings => {
                let exec = "cosmic-settings bluetooth".to_string();
                if let Some(tx) = self.token_tx.as_ref() {
                    let _ = tx.send(TokenRequest {
                        app_id: Self::APP_ID.to_string(),
                        exec,
                    });
                }
            }
            Message::Token(u) => match u {
                TokenUpdate::Init(tx) => {
                    self.token_tx = Some(tx);
                }
                TokenUpdate::Finished => {
                    self.token_tx = None;
                }
                TokenUpdate::ActivationToken { token, .. } => {
                    let mut cmd = std::process::Command::new("cosmic-settings");
                    cmd.arg("bluetooth");
                    if let Some(token) = token {
                        cmd.env("XDG_ACTIVATION_TOKEN", &token);
                        cmd.env("DESKTOP_STARTUP_ID", &token);
                    }
                    tokio::spawn(cosmic_launch::process::spawn(cmd));
                }
            },
            Message::ToggleBluetooth(enabled) => {
                if self.bluetooth_enabled() == enabled {
                    return Task::none();
                }
                let Some(connection) = self.connection.clone() else {
                    return Task::none();
                };
                return Task::batch(self.adapters.iter_mut().map(|(path, adapter)| {
                    adapter.enabled = if enabled {
                        Active::Enabling
                    } else {
                        Active::Disabling
                    };
                    let (connection, path) = (connection.clone(), path.clone());
                    cosmic::task::future(async move {
                        Message::Bluetooth(change_adapter_status(connection, path, enabled).await)
                    })
                }));
            }
            Message::Surface(a) => {
                return cosmic::task::message(cosmic::Action::Surface(a));
            }
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        let icon_name = if self.bluetooth_enabled() {
            "cosmic-applet-bluetooth-active-symbolic"
        } else {
            "cosmic-applet-bluetooth-disabled-symbolic"
        };

        self.core
            .applet
            .autosize_window(
                self.core
                    .applet
                    .icon_button(icon_name)
                    .on_press(Message::TogglePopup),
            )
            .into()
    }

    fn view_window(&self, _id: window::Id) -> Element<'_, Message> {
        let Spacing {
            space_xxs, space_s, ..
        } = theme::active().cosmic().spacing;

        let bluetooth_enabled = self.bluetooth_enabled();
        let confirming = self.request_confirmation.as_ref().map(|(path, _, _)| path);

        let mut known_devices: Vec<_> = self
            .devices
            .iter()
            .filter(|(path, device)| {
                Some(*path) != confirming && (device.paired || device.enabled != Active::Disabled)
            })
            .collect();
        known_devices.sort_by_cached_key(|(_, device)| {
            let status = match device.enabled {
                Active::Enabled => 0,
                Active::Enabling => 1,
                Active::Disabling => 2,
                Active::Disabled => 3,
            };
            (status, device.alias_or_addr().to_lowercase())
        });

        let mut known_bluetooth = Vec::new();
        for (path, dev) in known_devices {
            let mut row = row![
                icon::from_name(dev.icon).size(16).symbolic(true),
                text::body(dev.alias_or_addr())
                    .align_x(Alignment::Start)
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
            ]
            .align_y(Alignment::Center)
            .spacing(12);

            if let Some(battery) = dev.battery.as_deref().and_then(|b| b.parse::<u8>().ok()) {
                let icon = match battery {
                    b if (20..40).contains(&b) => "battery-low",
                    b if b < 20 => "battery-caution",
                    _ => "battery",
                };
                let status = row!(
                    icon::from_name(icon).symbolic(true).size(14),
                    text::body(format!("{battery}%"))
                )
                .align_y(Alignment::Center)
                .spacing(2)
                .width(Length::Shrink);

                let content = container(status)
                    .align_x(Alignment::End)
                    .align_y(Alignment::Center);

                row = row.push(content);
            }

            match dev.enabled {
                Active::Enabled => {
                    row = row.push(
                        text::body(fl!("connected"))
                            .align_x(Alignment::End)
                            .align_y(Alignment::Center),
                    );
                }
                Active::Enabling | Active::Disabling => {
                    row = row.push(indeterminate_circular().size(24.0));
                }
                Active::Disabled => {}
            }

            known_bluetooth.push(
                menu_button(row)
                    .on_press(match dev.enabled {
                        Active::Enabled => Message::Disconnect(path.clone()),
                        Active::Disabled => Message::Connect(path.clone()),
                        Active::Enabling => Message::CancelConnect(path.clone()),
                        Active::Disabling => Message::Ignore,
                    })
                    .into(),
            );
        }

        let mut content = column![column![padded_control(
            toggler(bluetooth_enabled)
                .label(fl!("bluetooth"))
                .on_toggle(Message::ToggleBluetooth)
                .width(Length::Fill)
                .text_size(14)
        ),],]
        .align_x(Alignment::Center)
        .padding([8, 0]);
        if !known_bluetooth.is_empty() {
            content = content
                .push(padded_control(divider::horizontal::default()).padding([space_xxs, space_s]));
            content = content.push(Column::with_children(known_bluetooth));
        }
        let dropdown_icon = if self.show_visible_devices {
            "go-up-symbolic"
        } else {
            "go-down-symbolic"
        };
        let available_connections_btn = menu_button(row![
            text::body(fl!("other-devices"))
                .width(Length::Fill)
                .height(Length::Fixed(24.0))
                .align_y(Alignment::Center),
            container(icon::from_name(dropdown_icon).size(16).symbolic(true))
                .center(Length::Fixed(24.0))
        ])
        .on_press(Message::ToggleVisibleDevices(!self.show_visible_devices));
        if bluetooth_enabled {
            content = content
                .push(padded_control(divider::horizontal::default()).padding([space_xxs, space_s]));
            content = content.push(available_connections_btn);
        }
        let mut list_column: Vec<Element<'_, Message>> = Vec::with_capacity(self.devices.len());

        if let Some((path, passkey, _)) = self.request_confirmation.as_ref() {
            let device = self.devices.get(path);
            let name = device.map_or_else(|| path.to_string(), |d| d.alias_or_addr().to_owned());
            let row = column![
                padded_control(row![
                    icon::from_name(device.map_or("bluetooth-symbolic", |d| d.icon))
                        .size(16)
                        .symbolic(true),
                    text::body(name.clone())
                        .align_x(Alignment::Start)
                        .align_y(Alignment::Center)
                        .width(Length::Fill)
                ]),
                padded_control(
                    text::body(fl!("confirm-pin", HashMap::from([("deviceName", name)])))
                        .align_x(Alignment::Start)
                        .align_y(Alignment::Center)
                        .width(Length::Fill)
                ),
                padded_control(
                    text::title3(format!("{passkey:06}"))
                        .center()
                        .width(Length::Fixed(280.0))
                )
                .align_x(Alignment::Center),
                padded_control(
                    row![
                        button::custom(text::body(fl!("cancel")).center())
                            .padding([4, 0])
                            .height(Length::Fixed(28.0))
                            .width(Length::Fixed(105.0))
                            .on_press(Message::Cancel),
                        button::custom(text::body(fl!("confirm")).center())
                            .padding([4, 0])
                            .height(Length::Fixed(28.0))
                            .width(Length::Fixed(105.0))
                            .on_press(Message::Confirm),
                    ]
                    .spacing(self.core.system_theme().cosmic().space_xxs())
                    .width(Length::Shrink)
                    .align_y(Alignment::Center)
                )
                .align_x(Alignment::Center)
            ];
            list_column.push(row.into());
        }
        let mut visible_devices_count = 0;
        if self.show_visible_devices && bluetooth_enabled {
            let mut available_devices: Vec<_> = self
                .devices
                .iter()
                .filter(|(path, device)| {
                    Some(*path) != confirming
                        && !device.paired
                        && device.enabled == Active::Disabled
                        && (device.has_alias() || device.is_known_device_type())
                })
                .collect();
            available_devices
                .sort_by_cached_key(|(_, device)| device.alias_or_addr().to_lowercase());

            let mut visible_devices = column![];
            for (path, dev) in available_devices {
                let row = row![
                    icon::from_name(dev.icon).size(16).symbolic(true),
                    text::body(dev.alias_or_addr()).align_x(Alignment::Start),
                ]
                .align_y(Alignment::Center)
                .spacing(12);
                visible_devices = visible_devices.push(
                    menu_button(row.width(Length::Fill)).on_press(Message::Connect(path.clone())),
                );
                visible_devices_count += 1;
            }
            list_column.push(visible_devices.into());
        }
        let item_counter = visible_devices_count
                // request confirmation is pretty big
                + if self.request_confirmation.is_some() {
                    5
                } else {
                    0
                };

        if item_counter > 10 {
            content = content
                .push(scrollable(Column::with_children(list_column)).height(Length::Fixed(300.0)));
        } else {
            content = content.push(Column::with_children(list_column));
        }
        content = content
            .push(padded_control(divider::horizontal::default()).padding([space_xxs, space_s]))
            .push(menu_button(text::body(fl!("settings"))).on_press(Message::OpenSettings));

        self.core.applet.popup_container(content).into()
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            activation_token_subscription(0).map(Message::Token),
            Subscription::run(bluetooth_subscription),
        ])
    }

    fn style(&self) -> Option<iced::theme::Style> {
        Some(cosmic::applet::style())
    }

    fn on_close_requested(&self, id: window::Id) -> Option<Message> {
        Some(Message::CloseRequested(id))
    }
}

fn bluetooth_subscription() -> impl Stream<Item = Message> {
    stream::channel(1, async |mut output: mpsc::Sender<Message>| {
        let connection = match zbus::Connection::system().await {
            Ok(connection) => connection,
            Err(why) => {
                tracing::error!("Failed to connect to the system bus: {why}");
                return;
            }
        };

        _ = output.send(Message::Connection(connection.clone())).await;

        let (tx, mut rx) = mpsc::channel(1);

        let watchers = pin!(futures::future::join(
            subscription::watch(connection.clone(), tx.clone()),
            agent::watch(connection, tx),
        ));

        let forwarder = pin!(async move {
            while let Some(event) = rx.next().await {
                if output.send(Message::Bluetooth(event)).await.is_err() {
                    break;
                }
            }
        });

        futures::future::select(watchers, forwarder).await;
    })
}
