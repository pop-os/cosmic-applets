// SPDX-License-Identifier: GPL-3.0-only

use cosmic::iced::Subscription;
use futures::{FutureExt, StreamExt, future};
use zbus::{Connection, fdo::DBusProxy, names::BusName, proxy};

const DAEMON_NAME: &str = "com.system76.CosmicSettingsDaemon";

#[derive(Clone, Copy, Debug)]
pub struct Ups {
    pub on_battery: bool,
    pub percent: f64,
    pub time_to_empty: i64,
}

#[proxy(
    default_service = "com.system76.CosmicSettingsDaemon",
    interface = "com.system76.CosmicSettingsDaemon",
    default_path = "/com/system76/CosmicSettingsDaemon"
)]
trait SettingsDaemon {
    #[zbus(property)]
    fn ups(&self) -> zbus::Result<(bool, bool, f64, i64)>;
}

async fn wait_for_daemon(connection: &Connection) -> zbus::Result<()> {
    let dbus = DBusProxy::new(connection).await?;
    let mut owner_changed = dbus
        .receive_name_owner_changed_with_args(&[(0, DAEMON_NAME)])
        .await?;
    if !dbus.name_has_owner(BusName::try_from(DAEMON_NAME)?).await? {
        owner_changed.next().await;
    }
    Ok(())
}

pub fn ups_subscription() -> Subscription<Option<Ups>> {
    Subscription::run(|| {
        async {
            let proxy = async {
                let connection = Connection::session().await?;
                wait_for_daemon(&connection).await?;
                SettingsDaemonProxy::new(&connection).await
            };
            let proxy = match proxy.await {
                Ok(proxy) => proxy,
                Err(err) => {
                    tracing::error!("Failed to connect to the settings daemon: {err}");
                    return future::pending().await;
                }
            };
            proxy
                .receive_ups_changed()
                .await
                .filter_map(|ups| async move {
                    let (present, on_battery, percent, time_to_empty) = ups.get().await.ok()?;
                    Some(present.then_some(Ups {
                        on_battery,
                        percent,
                        time_to_empty,
                    }))
                })
        }
        .flatten_stream()
    })
}
