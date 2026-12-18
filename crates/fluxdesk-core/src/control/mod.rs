pub mod clipboard;
pub mod tls;
pub mod transfer;

pub use clipboard::spawn_clipboard_watcher;
pub use transfer::{TransferDirection, TransferRecord, TransferStatus};

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use fluxdesk_proto::{
        DEFAULT_QUIC_PORT, DeviceIdentity, MediaCapabilities, NodeCapabilities, OsKind,
        RuntimeVersions,
    };
    use tokio::sync::oneshot;

    use super::*;
    use crate::mux::{
        QuicPathProfile, QuicServer, ReliableChannelKind, UnifiedQuicSession,
        connect_quic_session, receive_file_over_quic, send_file_on_quic_conn,
    };

    fn test_caps(device_id: &str, quic_port: u16) -> NodeCapabilities {
        NodeCapabilities {
            device_id: device_id.to_string(),
            hostname: "test-node".to_string(),
            os: OsKind::current(),
            arch: std::env::consts::ARCH.to_string(),
            quic_port,
            host_enabled: true,
            virtual_display_supported: false,
            displays: vec![],
            media: MediaCapabilities::default(),
            lan_addrs: vec![],
            versions: RuntimeVersions::default(),
        }
    }

    #[tokio::test]
    async fn file_transfer_over_quic_mtls() {
        let host_id = DeviceIdentity::generate();
        let ctrl_id = DeviceIdentity::generate();
        let host_caps = test_caps(host_id.device_id(), DEFAULT_QUIC_PORT);
        let ctrl_caps = test_caps(ctrl_id.device_id(), DEFAULT_QUIC_PORT);

        let unique = uuid::Uuid::new_v4().to_string();
        let base_tmp = std::env::temp_dir().join(format!("fluxdesk-ft-{unique}"));
        let rx_dir = base_tmp.join("rx");
        std::fs::create_dir_all(&rx_dir).unwrap();
        let src_file = base_tmp.join("sample-payload.bin");
        let payload: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src_file, &payload).unwrap();

        let (sess_tx, sess_rx) = oneshot::channel::<UnifiedQuicSession>();
        let sess_tx = Arc::new(Mutex::new(Some(sess_tx)));

        let srv = QuicServer::start(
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

        let (_ep, cli_sess) = connect_quic_session(
            &ctrl_id,
            Some(host_id.device_id().to_string()),
            addr,
            QuicPathProfile::LanDirect,
            ctrl_caps,
            "ft-net",
            "ft-secret",
        )
        .await
        .unwrap();
        let host_sess = sess_rx.await.unwrap();

        let rx_dir_srv = rx_dir.clone();
        let srv_task = tokio::spawn(async move {
            let (send, mut recv) = host_sess.connection.accept_bi().await.unwrap();
            let mut tag = [0u8; 1];
            recv.read_exact(&mut tag).await.unwrap();
            assert_eq!(
                ReliableChannelKind::from_u8(tag[0]),
                Some(ReliableChannelKind::FileTransfer)
            );
            receive_file_over_quic(send, recv, &rx_dir_srv, "ctrl-node", |_| {})
                .await
                .unwrap()
        });

        let mut updates = Vec::new();
        let rec = send_file_on_quic_conn(
            &cli_sess.connection,
            &src_file,
            "host-node",
            25_000,
            |r| updates.push(r),
        )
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
