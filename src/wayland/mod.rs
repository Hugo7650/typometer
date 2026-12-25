use crate::{interaction::Interaction, session::cancelled};
mod capture;
mod eis;

use crate::capture::Capture;
use crate::{benchmark, results::Sample, vision::Frame};
use futures_util::{StreamExt, pin_mut};
use std::sync::Arc;

use crate::{
    input::{Key, Keyboard},
    vision::Roi,
};
use anyhow::{Context, Result, bail, ensure};
use ashpd::desktop::{
    PersistMode, Session,
    remote_desktop::{DeviceType, KeyState, RemoteDesktop},
    screencast::{CursorMode, HasScreencastSession, Screencast, SourceType},
};
use std::time::{Duration, Instant};

pub struct Portal {
    desktop: RemoteDesktop<'static>,
    session: Session<'static, RemoteDesktop<'static>>,
    screen: Screencast<'static>,
    node: u32,
}

impl Portal {
    async fn connect(cancel: &mut Option<tokio::sync::oneshot::Receiver<()>>) -> Result<Self> {
        ensure!(
            std::env::var_os("WAYLAND_DISPLAY").is_some()
                || std::env::var_os("WAYLAND_SOCKET").is_some(),
            "run typometer from a terminal in a native Wayland desktop session"
        );
        let proxies = async {
            let desktop = RemoteDesktop::new()
                .await
                .context("RemoteDesktop portal unavailable")?;
            let screen = Screencast::new()
                .await
                .context("ScreenCast portal unavailable")?;
            Ok::<_, anyhow::Error>((desktop, screen))
        };
        let (desktop, screen) = tokio::select! {
            stopped = cancelled(cancel) => stopped?,
            proxies = proxies => proxies?,
        };
        let session = desktop
            .create_session()
            .await
            .context("create RemoteDesktop session")?;
        let authorized = tokio::select! {
            biased;
            stopped = cancelled(cancel) => stopped,
            node = authorize(&desktop, &screen, &session) => node,
        };
        match authorized {
            Ok(node) => Ok(Self {
                desktop,
                session,
                screen,
                node,
            }),
            Err(error) => {
                let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
                Err(error)
            }
        }
    }

    pub async fn closed(&self) -> Result<impl futures_util::Stream<Item = ()>> {
        Ok(self.session.receive_closed().await?)
    }

    pub async fn close(&self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.session.close()).await;
    }

    pub async fn capture(&self, roi: Option<Roi>) -> Result<Capture> {
        let fd = self
            .screen
            .open_pipe_wire_remote(&self.session)
            .await
            .context("open authorized PipeWire remote")?;
        capture::start(fd, self.node, roi)
    }

    pub async fn input(&self) -> Result<Input<'_>> {
        match self.desktop.connect_to_eis(&self.session).await {
            Ok(fd) => {
                let keyboard =
                    tokio::time::timeout(Duration::from_secs(5), eis::Keyboard::connect(fd))
                        .await
                        .context("EIS did not provide a keyboard in time")??;
                Ok(Input::Eis(Box::new(keyboard)))
            }
            Err(ashpd::Error::RequiresVersion(..)) => Ok(Input::Dbus {
                portal: self,
                release_pending: None,
            }),
            Err(error) if eis_unavailable(&error) => Ok(Input::Dbus {
                portal: self,
                release_pending: None,
            }),
            Err(error) => Err(error).context("connect Portal EIS keyboard"),
        }
    }
}

fn eis_unavailable(error: &ashpd::Error) -> bool {
    let message = match error {
        ashpd::Error::Zbus(error) => error.to_string(),
        ashpd::Error::Portal(error) => error.to_string(),
        _ => return false,
    };
    let message = message.to_ascii_lowercase();
    message.contains("unknownmethod")
        || message.contains("not supported")
        || message.contains("not implemented")
}

async fn authorize(
    desktop: &RemoteDesktop<'_>,
    screen: &Screencast<'_>,
    session: &Session<'_, RemoteDesktop<'_>>,
) -> Result<u32> {
    let devices = desktop
        .available_device_types()
        .await
        .context("query Portal input devices")?;
    ensure!(
        devices.contains(DeviceType::Keyboard),
        "Portal backend does not offer keyboard input"
    );
    desktop
        .select_devices(
            session,
            DeviceType::Keyboard.into(),
            None,
            PersistMode::DoNot,
        )
        .await
        .context("select Portal keyboard")?
        .response()
        .context("Portal keyboard selection rejected")?;
    select_display(screen, session).await?;
    let granted = desktop
        .start(session, None)
        .await
        .context("start Portal authorization")?
        .response()
        .context("Portal authorization was cancelled or denied")?;
    ensure!(
        granted.devices().contains(DeviceType::Keyboard),
        "keyboard access was not granted"
    );
    let Some([stream]) = granted.streams() else {
        bail!("select exactly one display to capture")
    };
    Ok(stream.pipe_wire_node_id())
}

async fn select_display(
    screen: &Screencast<'_>,
    session: &Session<'_, impl HasScreencastSession>,
) -> Result<()> {
    let modes = screen
        .available_cursor_modes()
        .await
        .context("query Portal cursor modes")?;
    let cursor = if modes.contains(CursorMode::Hidden) {
        CursorMode::Hidden
    } else {
        CursorMode::Embedded
    };
    screen
        .select_sources(
            session,
            cursor,
            SourceType::Monitor.into(),
            false,
            None,
            PersistMode::DoNot,
        )
        .await
        .context("select a display")?
        .response()
        .context("Portal display selection rejected")?;
    Ok(())
}

impl Key {
    fn keysym(self) -> i32 {
        match self {
            Self::Period => 0x2e,
            Self::Backspace => 0xff08,
        }
    }
}

pub enum Input<'a> {
    Eis(Box<eis::Keyboard>),
    Dbus {
        portal: &'a Portal,
        release_pending: Option<i32>,
    },
}

impl Input<'_> {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Eis(_) => "eis",
            Self::Dbus { .. } => "portal-notify-keysym",
        }
    }

    pub async fn release(&mut self) -> Result<()> {
        if let Self::Dbus {
            portal,
            release_pending,
        } = self
            && let Some(keysym) = *release_pending
        {
            tokio::time::timeout(
                Duration::from_secs(2),
                portal
                    .desktop
                    .notify_keyboard_keysym(&portal.session, keysym, KeyState::Released),
            )
            .await
            .context("Portal key release timed out")??;
            *release_pending = None;
        }
        Ok(())
    }
}

impl Keyboard for Input<'_> {
    async fn press(&mut self, key: Key) -> Result<Instant> {
        match self {
            Self::Eis(keyboard) => keyboard.press(key),
            Self::Dbus {
                portal,
                release_pending,
            } => {
                let keysym = key.keysym();
                *release_pending = Some(keysym);
                let sent = Instant::now();
                let down = tokio::time::timeout(
                    Duration::from_secs(2),
                    portal.desktop.notify_keyboard_keysym(
                        &portal.session,
                        keysym,
                        KeyState::Pressed,
                    ),
                )
                .await;
                self.release().await?;
                down.context("Portal key-down timed out")??;
                Ok(sent)
            }
        }
    }
}

pub const PLATFORM: &str = "wayland";
pub const CAPTURE_BACKEND: &str = "pipewire";
pub const TIME_BASIS: &str = "monotonic/pipewire-frame-ready";

pub fn initialize() -> Result<()> {
    Ok(())
}

pub fn desktop() -> Option<String> {
    std::env::var("XDG_CURRENT_DESKTOP").ok()
}

pub async fn measure(
    roi: Option<Roi>,
    settings: &benchmark::Settings,
    samples: &mut Vec<Sample>,
    backend: &mut Option<&'static str>,
    measured_roi: &mut Option<Roi>,
    interaction: &Interaction,
    mut cancel: Option<tokio::sync::oneshot::Receiver<()>>,
) -> Result<()> {
    interaction.publish(crate::interaction::Progress::Authorizing);
    let portal = Portal::connect(&mut cancel).await?;
    let result = async {
        let setup = async {
            let closed = portal.closed().await?;
            let input = portal.input().await?;
            let capture = portal.capture(roi).await?;
            Ok::<_, anyhow::Error>((closed, input, capture))
        };
        let (closed, mut input, mut capture) = tokio::select! {
            biased;
            stopped = cancelled(&mut cancel) => stopped?,
            initialized = setup => initialized?,
        };
        pin_mut!(closed);
        *backend = Some(input.name());
        let start = Instant::now();
        let run = async {
            interaction.confirm(settings.countdown).await?;
            benchmark::run(
                &mut capture,
                &mut input,
                settings,
                start,
                samples,
                measured_roi,
                interaction,
            )
            .await
        };
        let result = tokio::select! {
            biased;
            _ = closed.next() => Err(anyhow::anyhow!("Wayland session was closed")),
            stopped = cancelled(&mut cancel) => stopped,
            result = run => result,
        };
        interaction.finish_capture(&capture);
        let release = input.release().await;
        result.and(release)
    }
    .await;
    portal.close().await;
    result
}

pub async fn probe(duration: Option<Duration>) -> Result<Arc<Frame>> {
    let screen = Screencast::new()
        .await
        .context("ScreenCast portal unavailable")?;
    let session = screen
        .create_session()
        .await
        .context("create ScreenCast session")?;
    let result = async {
        select_display(&screen, &session).await?;
        let granted = screen
            .start(&session, None)
            .await?
            .response()
            .context("Portal authorization was cancelled or denied")?;
        let [stream] = granted.streams() else {
            bail!("select exactly one display to capture");
        };
        let fd = screen
            .open_pipe_wire_remote(&session)
            .await
            .context("open authorized PipeWire remote")?;
        let mut capture = capture::start(fd, stream.pipe_wire_node_id(), None)?;
        let (_, frame) = capture.frame(None, Duration::from_secs(5)).await?;
        if let Some(duration) = duration {
            capture::trace(&mut capture, duration).await?;
        }
        Ok(frame)
    }
    .await;
    let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
    result
}
