pub mod clipboard;
pub mod clipboard_ipc;
pub mod clipboard_tree;
pub mod tls;
pub mod transfer;

pub use clipboard_ipc::{WindowsClipboardBridge, run_windows_clipboard_agent};
pub use clipboard_tree::ClipboardOutbound;
pub use transfer::{TransferDirection, TransferRecord, TransferStatus};

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use fluxdesk_proto::{
        ControlMessage, DEFAULT_SERVICE_PORT, DeviceIdentity, MediaCapabilities, NodeCapabilities,
        OsKind, RuntimeVersions,
    };
    use tokio::sync::oneshot;

    use super::*;
    use crate::mux::{
        ControlServer, ControlSession, connect_control_session, receive_file_over_tcp,
        send_file_over_tcp,
    };

    fn test_caps(device_id: &str, service_port: u16) -> NodeCapabilities {
        NodeCapabilities {
            device_id: device_id.to_string(),
            hostname: "test-node".to_string(),
            os: OsKind::current(),
            arch: std::env::consts::ARCH.to_string(),
            service_port,
            host_enabled: true,
            virtual_display_supported: false,
            displays: vec![],
            media: MediaCapabilities::default(),
            lan_addrs: vec![],
            versions: RuntimeVersions::default(),
        }
    }

    #[tokio::test]
    async fn file_transfer_over_mtls_tcp() {
        let host_id = DeviceIdentity::generate();
        let ctrl_id = DeviceIdentity::generate();
        let host_caps = test_caps(host_id.device_id(), DEFAULT_SERVICE_PORT);
        let ctrl_caps = test_caps(ctrl_id.device_id(), DEFAULT_SERVICE_PORT);

        let unique = uuid::Uuid::new_v4().to_string();
        let base_tmp = std::env::temp_dir().join(format!("fluxdesk-ft-{unique}"));
        let rx_dir = base_tmp.join("rx");
        std::fs::create_dir_all(&rx_dir).unwrap();
        let src_file = base_tmp.join("sample-payload.bin");
        let payload: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src_file, &payload).unwrap();

        let (sess_tx, sess_rx) = oneshot::channel::<ControlSession>();
        let sess_tx = Arc::new(Mutex::new(Some(sess_tx)));

        let srv = ControlServer::start(
            &host_id,
            "host-node",
            0,
            "ft-net".to_string(),
            "ft-secret".to_string(),
            Arc::new(move || host_caps.clone()),
            Arc::new(move |sess| {
                if let Some(ch) = sess_tx.lock().unwrap().take() {
                    let _ = ch.send(sess);
                }
            }),
        )
        .await
        .unwrap();
        let addr = SocketAddr::new("127.0.0.1".parse().unwrap(), srv.listen_addr().port());

        let mut cli_sess = connect_control_session(
            &ctrl_id,
            Some(host_id.device_id().to_string()),
            addr,
            false,
            ctrl_caps,
            "ft-net",
            "ft-secret",
        )
        .await
        .unwrap();
        let mut host_sess = sess_rx.await.unwrap();

        let rx_dir_srv = rx_dir.clone();
        let srv_task = tokio::spawn(async move {
            let ControlMessage::FileOffer {
                transfer_id,
                file_name,
                total_bytes,
                sha256,
            } = host_sess.recv_control().await.unwrap()
            else {
                panic!("expected FileOffer");
            };
            receive_file_over_tcp(
                &mut host_sess,
                transfer_id,
                file_name,
                total_bytes,
                sha256,
                &rx_dir_srv,
                "ctrl-node",
                |_| {},
            )
            .await
            .unwrap()
        });

        let mut updates = Vec::new();
        let rec = send_file_over_tcp(&mut cli_sess, &src_file, "host-node", 25_000, |r| {
            updates.push(r)
        })
        .await
        .unwrap();
        assert_eq!(rec.status, TransferStatus::Verified);
        assert_eq!(rec.transferred_bytes, payload.len() as u64);
        assert!(!updates.is_empty());

        let srv_rec = srv_task.await.unwrap();
        assert_eq!(srv_rec.status, TransferStatus::Verified);
        let received = std::fs::read(rx_dir.join("sample-payload.bin")).unwrap();
        assert_eq!(received, payload);

        drop(cli_sess);
        srv.shutdown().await;
        let _ = std::fs::remove_dir_all(&base_tmp);
    }
}
