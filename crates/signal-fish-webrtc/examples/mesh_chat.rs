//! # Mesh chat over native WebRTC
//!
//! Two players in one process join a room on a Signal Fish server, start the
//! game, and exchange messages over direct WebRTC data channels with
//! [`Str0mDriver`]: one on the reliable channel (`MeshController::send_to`) and
//! one on the unreliable channel ([`DriverHandle::send`]).
//!
//! ## Running
//!
//! Start a server (mesh sessions are its default topology), then:
//!
//! ```sh
//! SIGNAL_FISH_URL=ws://127.0.0.1:3536/v2/ws \
//!   cargo run -p signal-fish-webrtc --example mesh_chat
//! ```

use std::error::Error;
use std::time::Duration;

use signal_fish_client::webrtc::{MeshController, MeshEvent};
use signal_fish_client::{
    JoinRoomParams, PlayerId, SignalFishConfig, SignalFishEvent, WebSocketTransport,
};
use signal_fish_webrtc::{Channel, DriverConfig, DriverHandle, Str0mDriver};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const WAIT: Duration = Duration::from_secs(20);

struct Player {
    name: &'static str,
    mesh: MeshController<Str0mDriver>,
    handle: DriverHandle,
    id: PlayerId,
}

impl Player {
    async fn connect(url: &str, name: &'static str) -> Result<Self> {
        let driver = Str0mDriver::new(DriverConfig::default())?;
        let handle = driver.handle();
        let transport = WebSocketTransport::connect(url).await?;
        let mesh = MeshController::start(transport, SignalFishConfig::new("mesh-chat"), driver);
        let mut player = Self {
            name,
            mesh,
            handle,
            id: PlayerId::nil(),
        };
        player
            .next(|event| matches!(event, SignalFishEvent::Authenticated { .. }).then_some(()))
            .await?;
        Ok(player)
    }

    /// Waits for the next signaling event that `pick` accepts.
    async fn next<T>(&mut self, mut pick: impl FnMut(&SignalFishEvent) -> Option<T>) -> Result<T> {
        let wait = async {
            while let Some(event) = self.mesh.recv().await {
                if let MeshEvent::Signaling(event) = event {
                    if let Some(found) = pick(&event) {
                        return Ok(found);
                    }
                }
            }
            Err(format!("{}: the connection closed", self.name).into())
        };
        tokio::time::timeout(WAIT, wait)
            .await
            .map_err(|_| format!("{}: timed out", self.name))?
    }

    async fn join(&mut self, code: Option<&str>) -> Result<String> {
        let params = JoinRoomParams::new("mesh-chat", self.name);
        let params = match code {
            Some(code) => params.with_room_code(code),
            None => params,
        };
        self.mesh.join_room(params)?;
        let (code, id) = self
            .next(|event| match event {
                SignalFishEvent::RoomJoined {
                    room_code,
                    player_id,
                    ..
                } => Some((room_code.clone(), *player_id)),
                _ => None,
            })
            .await?;
        self.id = id;
        Ok(code)
    }

    /// Marks the player ready and waits until the server has applied it.
    async fn ready(&mut self) -> Result<()> {
        self.mesh.set_ready()?;
        self.mesh.client_mut().ping()?;
        self.next(|event| matches!(event, SignalFishEvent::Pong).then_some(()))
            .await
    }

    /// Handles one mesh event; returns a line to print.
    fn on_event(&mut self, event: Option<MeshEvent>) -> Result<Option<String>> {
        let line = match event.ok_or_else(|| format!("{}: the connection closed", self.name))? {
            MeshEvent::PeerConnected(peer) => {
                self.mesh
                    .send_to(peer, format!("hello from {}", self.name).as_bytes());
                self.handle.send(
                    peer,
                    Channel::Unreliable,
                    format!("a fast update from {}", self.name).as_bytes(),
                )?;
                format!("{}: connected to {peer}", self.name)
            }
            MeshEvent::Data { from, data } => {
                format!(
                    "{}: {from} says {:?}",
                    self.name,
                    String::from_utf8_lossy(&data)
                )
            }
            MeshEvent::PeerDisconnected(peer) => {
                // A pair that cannot connect directly falls back to the relay.
                format!(
                    "{}: no direct link to {peer}; use the server relay",
                    self.name
                )
            }
            MeshEvent::Signaling(_) => return Ok(None),
        };
        Ok(Some(line))
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let url =
        std::env::var("SIGNAL_FISH_URL").unwrap_or_else(|_| "ws://127.0.0.1:3536/v2/ws".into());
    let mut alpha = Player::connect(&url, "alpha").await?;
    let code = alpha.join(None).await?;
    let mut bravo = Player::connect(&url, "bravo").await?;
    bravo.join(Some(&code)).await?;
    println!("room {code}: alpha {} and bravo {}", alpha.id, bravo.id);
    alpha.ready().await?;
    bravo.ready().await?;
    alpha.mesh.start_game()?;

    // Each player connects to the other and receives two messages.
    let mut lines = 0_u8;
    let deadline = tokio::time::sleep(WAIT);
    tokio::pin!(deadline);
    while lines < 6 {
        let line = tokio::select! {
            event = alpha.mesh.recv() => alpha.on_event(event)?,
            event = bravo.mesh.recv() => bravo.on_event(event)?,
            () = &mut deadline => return Err("timed out waiting for the direct link".into()),
        };
        if let Some(line) = line {
            println!("{line}");
            lines = lines.saturating_add(1);
        }
    }
    alpha.mesh.shutdown().await;
    bravo.mesh.shutdown().await;
    Ok(())
}
