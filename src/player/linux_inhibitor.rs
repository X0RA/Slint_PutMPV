//! D-Bus inhibition with independent display and idle requests. Unlike the
//! keepawake Linux backend, releasing after a service disappears is fallible
//! and must not panic (release builds abort the process on panic).

use std::collections::HashMap;

use tracing::{debug, warn};
use zbus::blocking::{fdo::DBusProxy, Connection, Proxy};
use zbus::names::BusName;
use zbus::zvariant::{OwnedFd, OwnedObjectPath, Value};

use super::sleep_inhibitor::InhibitionKind;

const APP_ID: &str = "io.github.x0ra.putmpv";
const APP_NAME: &str = "PutMPV";
const REASON: &str = "Video playback";
/// `GSM_INHIBITOR_FLAG_IDLE` / `org.freedesktop.portal.Inhibit` idle flag.
const INHIBIT_IDLE_FLAG: u32 = 8;

pub enum KeepAwake {
    ScreenSaver {
        connection: Connection,
        cookie: u32,
    },
    GnomeSession {
        connection: Connection,
        cookie: u32,
    },
    Portal {
        connection: Connection,
        request_path: OwnedObjectPath,
    },
    Idle {
        _fd: OwnedFd,
    },
}

impl KeepAwake {
    pub fn acquire(kind: InhibitionKind) -> zbus::Result<Self> {
        match kind {
            InhibitionKind::Display => acquire_display(),
            InhibitionKind::Idle => {
                let connection = Connection::system()?;
                let proxy = Proxy::new(
                    &connection,
                    "org.freedesktop.login1",
                    "/org/freedesktop/login1",
                    "org.freedesktop.login1.Manager",
                )?;
                let fd = proxy.call("Inhibit", &("idle", APP_NAME, REASON, "block"))?;
                debug!("acquired systemd-logind idle inhibitor");
                Ok(Self::Idle { _fd: fd })
            }
        }
    }
}

fn acquire_display() -> zbus::Result<KeepAwake> {
    let connection = Connection::session()?;
    let dbus = DBusProxy::new(&connection)?;

    if has_owner(&dbus, "org.freedesktop.ScreenSaver") {
        match screensaver(&connection)
            .and_then(|proxy| proxy.call::<_, _, u32>("Inhibit", &(APP_ID, REASON)))
        {
            Ok(cookie) => {
                debug!("acquired org.freedesktop.ScreenSaver inhibitor");
                return Ok(KeepAwake::ScreenSaver { connection, cookie });
            }
            Err(e) => debug!("display inhibitor request failed: {e}"),
        }
    }

    if has_owner(&dbus, "org.gnome.SessionManager") {
        match gnome_session(&connection).and_then(|proxy| {
            proxy.call::<_, _, u32>("Inhibit", &(APP_ID, 0u32, REASON, INHIBIT_IDLE_FLAG))
        }) {
            Ok(cookie) => {
                debug!("acquired org.gnome.SessionManager idle inhibitor");
                return Ok(KeepAwake::GnomeSession { connection, cookie });
            }
            Err(e) => debug!("display inhibitor request failed: {e}"),
        }
    }

    // The portal may be installed and waiting for D-Bus activation.
    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
    options.insert("reason", Value::from(REASON));
    let request_path =
        portal_inhibit(&connection)?.call("Inhibit", &("", INHIBIT_IDLE_FLAG, options))?;
    debug!("acquired org.freedesktop.portal.Inhibit idle inhibitor");
    Ok(KeepAwake::Portal {
        connection,
        request_path,
    })
}

fn has_owner(dbus: &DBusProxy<'_>, name: &'static str) -> bool {
    BusName::try_from(name)
        .ok()
        .and_then(|bus_name| dbus.name_has_owner(bus_name).ok())
        .unwrap_or(false)
}

fn screensaver(connection: &Connection) -> zbus::Result<Proxy<'_>> {
    Proxy::new(
        connection,
        "org.freedesktop.ScreenSaver",
        "/org/freedesktop/ScreenSaver",
        "org.freedesktop.ScreenSaver",
    )
}

fn gnome_session(connection: &Connection) -> zbus::Result<Proxy<'_>> {
    Proxy::new(
        connection,
        "org.gnome.SessionManager",
        "/org/gnome/SessionManager",
        "org.gnome.SessionManager",
    )
}

fn portal_inhibit(connection: &Connection) -> zbus::Result<Proxy<'_>> {
    Proxy::new(
        connection,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Inhibit",
    )
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        match self {
            Self::ScreenSaver { connection, cookie } => {
                let result: zbus::Result<()> =
                    screensaver(connection).and_then(|proxy| proxy.call("UnInhibit", &(*cookie,)));
                if let Err(e) = result {
                    warn!("could not release ScreenSaver inhibitor: {e}");
                }
            }
            Self::GnomeSession { connection, cookie } => {
                let result: zbus::Result<()> = gnome_session(connection)
                    .and_then(|proxy| proxy.call("Uninhibit", &(*cookie,)));
                if let Err(e) = result {
                    warn!("could not release GNOME SessionManager inhibitor: {e}");
                }
            }
            Self::Portal {
                connection,
                request_path,
            } => {
                let result: zbus::Result<()> = Proxy::new(
                    connection,
                    "org.freedesktop.portal.Desktop",
                    request_path.as_ref(),
                    "org.freedesktop.portal.Request",
                )
                .and_then(|proxy| proxy.call("Close", &()));
                if let Err(e) = result {
                    warn!("could not release portal inhibitor: {e}");
                }
            }
            Self::Idle { .. } => {}
        }
    }
}
