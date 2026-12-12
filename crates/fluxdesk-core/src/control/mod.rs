pub mod client;
pub mod clipboard;
pub mod server;
pub mod tls;
pub mod transfer;

pub use client::ControlClient;
pub use clipboard::spawn_clipboard_watcher;
pub use server::{ControlServer, ControlServerHooks};
pub use transfer::{
    TransferDirection, TransferRecord, TransferStatus, send_file_over_control,
};

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use fluxdesk_proto::{DeviceIdentity, NodeCapabilities, OsKind, RuntimeVersions};
    use tokio::sync::oneshot;

    use super::*;

    fn test_caps(device_id: &str, sunshine_port: u16) -> NodeCapabilities {
        NodeCapabilities {
            device_id: device_id.to_string(),
            hostname: "test-node".to_string(),
            os: OsKind::current(),
            arch: std::env::consts::ARCH.to_string(),
            control_port: 0,
            mux_port: 39801,
            port_slot: 1,
            sunshine_base_port: sunshine_port,
            host_enabled: true,
            sunshine_running: true,
            virtual_display_supported: false,
            displays: vec![],
            apps: vec!["Desktop".to_string()],
            lan_addrs: vec![],
            versions: RuntimeVersions::default(),
        }
    }

    #[tokio::test]
    async fn control_server_tls_handshake_rebind_and_pair_flow() {
        let host_id = DeviceIdentity::generate();
        let ctrl_id = DeviceIdentity::generate();
        let host_caps = test_caps(host_id.device_id(), 48989);
        let ctrl_caps = test_caps(ctrl_id.device_id(), 47989);

        let hooks = Arc::new(ControlServerHooks {
            network_name: "unit-net".to_string(),
            network_secret: "unit-secret".to_string(),
            transfers_dir: std::env::temp_dir().join("fluxdesk-test-transfers"),
            origin_base_port: 47989,
            port_stride: 100,
            max_slots: 100,
            auto_virtual_display: false,
            capabilities: Arc::new(move || host_caps.clone()),
            on_pair_approval: Arc::new(|_, _, _| {
                let (tx, rx) = oneshot::channel();
                let _ = tx.send((true, None));
                rx
            }),
            on_submit_pin: Arc::new(|pin, _| {
                let (tx, rx) = oneshot::channel();
                let res = if pin == "4829" {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("unexpected pin"))
                };
                let _ = tx.send(res);
                rx
            }),
            on_transfer_event: Arc::new(|_| {}),
        });

        let server = ControlServer::start(&host_id, "host-node", 0, Arc::clone(&hooks))
            .await
            .unwrap();
        let port = server.listen_addr().port();

        let mut client = ControlClient::connect(
            &format!("127.0.0.1:{port}"),
            ctrl_caps,
            "unit-net",
            "unit-secret",
        )
        .await
        .unwrap();
        assert_eq!(client.peer_capabilities.sunshine_base_port, 48989);

        client
            .request_pair(
                "req-1".to_string(),
                ctrl_id.device_id().to_string(),
                "ctrl-node".to_string(),
                "4829".to_string(),
            )
            .await
            .unwrap();

        drop(client);
        server.shutdown().await;

        let server2 = ControlServer::start(&host_id, "host-node", port, hooks)
            .await
            .unwrap();
        assert_eq!(server2.listen_addr().port(), port);
        server2.shutdown().await;
    }

    #[tokio::test]
    async fn file_transfer_and_slot_conflict_over_tls() {
        let host_id = DeviceIdentity::generate();
        let ctrl_id = DeviceIdentity::generate();
        let host_caps = test_caps(host_id.device_id(), 48089);
        let ctrl_caps = test_caps(ctrl_id.device_id(), 48089);

        let unique = uuid::Uuid::new_v4().to_string();
        let base_tmp = std::env::temp_dir().join(format!("fluxdesk-ft-{unique}"));
        let rx_dir = base_tmp.join("rx");
        std::fs::create_dir_all(&rx_dir).unwrap();
        let src_file = base_tmp.join("sample-payload.bin");
        let payload: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src_file, &payload).unwrap();

        let hooks = Arc::new(ControlServerHooks {
            network_name: "ft-net".to_string(),
            network_secret: "ft-secret".to_string(),
            transfers_dir: rx_dir.clone(),
            origin_base_port: 47989,
            port_stride: 100,
            max_slots: 100,
            auto_virtual_display: false,
            capabilities: Arc::new(move || host_caps.clone()),
            on_pair_approval: Arc::new(|_, _, _| {
                let (tx, rx) = oneshot::channel();
                let _ = tx.send((false, None));
                rx
            }),
            on_submit_pin: Arc::new(|_, _| {
                let (tx, rx) = oneshot::channel();
                let _ = tx.send(Ok(()));
                rx
            }),
            on_transfer_event: Arc::new(|_| {}),
        });

        let server = ControlServer::start(&host_id, "host-node", 0, hooks)
            .await
            .unwrap();
        let port = server.listen_addr().port();

        let mut client = ControlClient::connect(
            &format!("127.0.0.1:{port}"),
            ctrl_caps,
            "ft-net",
            "ft-secret",
        )
        .await
        .unwrap();

        // 1. Verify SlotSync detects conflict on matching slot 1
        client
            .send_message(&fluxdesk_proto::ControlMessage::SlotSync {
                port_slot: 1,
                sunshine_base_port: 48089,
            })
            .await
            .unwrap();
        match client.recv_message().await.unwrap() {
            fluxdesk_proto::ControlMessage::SlotConflict {
                suggested_slot,
                suggested_base_port,
            } => {
                assert_ne!(suggested_slot, 1);
                assert_eq!(suggested_base_port, 47989 + suggested_slot * 100);
            }
            other => panic!("expected SlotConflict, got {other:?}"),
        }

        // 2. Verify multi-chunk file transfer with SHA256 verification
        let mut updates = Vec::new();
        let rec = send_file_over_control(&mut client, &src_file, "host-node", |r| {
            updates.push(r);
        })
        .await
        .unwrap();
        assert_eq!(rec.status, TransferStatus::Verified);
        assert_eq!(rec.transferred_bytes, payload.len() as u64);
        assert!(updates.len() >= 3);

        let received = std::fs::read(rx_dir.join("sample-payload.bin")).unwrap();
        assert_eq!(received, payload);

        drop(client);
        server.shutdown().await;
        let _ = std::fs::remove_dir_all(&base_tmp);
    }
}
