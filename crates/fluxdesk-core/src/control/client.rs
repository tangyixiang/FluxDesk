use anyhow::{Context, Result, bail};
use fluxdesk_proto::{
    ControlMessage, NodeCapabilities, compute_auth_proof, messages::PROTOCOL_VERSION, read_frame,
    write_frame,
};
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;

use crate::control::tls::build_tls_connector;

pub struct ControlClient {
    stream: tokio_rustls::client::TlsStream<TcpStream>,
    pub peer_capabilities: NodeCapabilities,
}

impl ControlClient {
    pub async fn connect(
        addr: &str,
        local_caps: NodeCapabilities,
        network_name: &str,
        network_secret: &str,
    ) -> Result<Self> {
        let connector = build_tls_connector();
        let tcp = TcpStream::connect(addr)
            .await
            .with_context(|| format!("failed to connect control plane at {addr}"))?;
        let server_name = ServerName::try_from("fluxdesk.local".to_string())
            .map_err(|e| anyhow::anyhow!("invalid server name: {e}"))?;
        let mut tls = connector.connect(server_name, tcp).await?;

        let auth_proof = compute_auth_proof(&local_caps.device_id, network_name, network_secret);
        write_frame(
            &mut tls,
            &ControlMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                auth_proof,
                capabilities: local_caps,
            },
        )
        .await?;

        let ControlMessage::HelloAck {
            accepted,
            reason,
            capabilities,
            ..
        } = read_frame(&mut tls).await?
        else {
            bail!("expected HelloAck from control peer");
        };

        if !accepted {
            bail!(
                "control handshake rejected: {}",
                reason.unwrap_or_else(|| "unknown reason".to_string())
            );
        }

        Ok(Self {
            stream: tls,
            peer_capabilities: capabilities,
        })
    }

    pub async fn request_pair(
        &mut self,
        request_id: String,
        controller_device_id: String,
        controller_name: String,
        pin: String,
    ) -> Result<()> {
        write_frame(
            &mut self.stream,
            &ControlMessage::PairRequest {
                request_id,
                controller_device_id,
                controller_name,
                pin,
            },
        )
        .await?;

        let ControlMessage::PairDecision {
            approved, reason, ..
        } = read_frame(&mut self.stream).await?
        else {
            bail!("expected PairDecision");
        };
        if !approved {
            bail!(
                "pair request denied: {}",
                reason.unwrap_or_else(|| "rejected by host".to_string())
            );
        }

        let ControlMessage::PairResult {
            success, message, ..
        } = read_frame(&mut self.stream).await?
        else {
            bail!("expected PairResult");
        };
        if !success {
            bail!(
                "host PIN submission failed: {}",
                message.unwrap_or_else(|| "unknown error".to_string())
            );
        }
        Ok(())
    }

    pub async fn send_message(&mut self, msg: &ControlMessage) -> Result<()> {
        write_frame(&mut self.stream, msg).await
    }

    pub async fn recv_message(&mut self) -> Result<ControlMessage> {
        read_frame(&mut self.stream).await
    }
}
