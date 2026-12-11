//! Token-authenticated gRPC client for the emulator control plane.

use std::time::Duration;

use anyhow::{Context, Result};
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Channel, Endpoint};
use tonic::{Request, Status};

use crate::pb::ctl::emulator_controller_client::EmulatorControllerClient;
use crate::pb::ctl::snapshot_service_client::SnapshotServiceClient;

#[derive(Clone)]
pub struct Auth(Option<tonic::metadata::AsciiMetadataValue>);

impl tonic::service::Interceptor for Auth {
    fn call(&mut self, mut req: Request<()>) -> Result<Request<()>, Status> {
        if let Some(v) = &self.0 {
            req.metadata_mut().insert("authorization", v.clone());
        }
        Ok(req)
    }
}

pub type Ctl = EmulatorControllerClient<InterceptedService<Channel, Auth>>;
pub type Snap = SnapshotServiceClient<InterceptedService<Channel, Auth>>;

#[derive(Clone)]
pub struct Grpc {
    pub ctl: Ctl,
    pub snap: Snap,
}

impl Grpc {
    pub async fn connect(port: u16, token: Option<&str>) -> Result<Self> {
        let channel = Endpoint::from_shared(format!("http://127.0.0.1:{port}"))?
            .tcp_nodelay(true)
            .connect_timeout(Duration::from_secs(3))
            // The emulator's gRPC server allows one ping per 5 minutes without data; pinging
            // more often makes it close the whole connection ("too many pings"), cutting the
            // clipboard, frame and input streams on it. A dead emulator is noticed through its
            // process anyway.
            .http2_keep_alive_interval(Duration::from_secs(330))
            .keep_alive_while_idle(false)
            .initial_stream_window_size(Some(4 << 20))
            .initial_connection_window_size(Some(16 << 20))
            .connect()
            .await
            .with_context(|| format!("connecting to emulator gRPC on 127.0.0.1:{port}"))?;
        let auth = Auth(match token {
            Some(t) => Some(format!("Bearer {t}").parse().context("invalid gRPC token")?),
            None => None,
        });
        let ctl = EmulatorControllerClient::with_interceptor(channel.clone(), auth.clone())
            .max_decoding_message_size(64 << 20)
            .max_encoding_message_size(64 << 20);
        let snap = SnapshotServiceClient::with_interceptor(channel, auth);
        Ok(Self { ctl, snap })
    }
}
