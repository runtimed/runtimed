//! Both ends of each channel, talking to each other.
//!
//! These tests use no async runtime, as the connections must not need one.
use std::future::Future;
use std::net::TcpListener;
use std::pin::pin;
use std::time::Duration;

use bytes::Bytes;
use futures::channel::oneshot;
use futures::executor::block_on;
use futures::future::{join, select, Either};
use jupyter_protocol::connection_info::Transport;
use jupyter_protocol::{
    ConnectionInfo, ExecuteRequest, JupyterMessage, JupyterMessageContent, KernelInfoRequest,
    StreamContent,
};
use jupyter_zmq_client::*;

const SESSION: &str = "client-session";

/// `None` if `future` takes longer than `limit`.
async fn within<T>(limit: Duration, future: impl Future<Output = T>) -> Option<T> {
    let (timer, elapsed) = oneshot::channel::<()>();
    std::thread::spawn(move || {
        std::thread::sleep(limit);
        drop(timer);
    });

    match select(pin!(future), elapsed).await {
        Either::Left((output, _)) => Some(output),
        Either::Right(_) => None,
    }
}

fn run(test: impl Future<Output = ()>) {
    block_on(within(Duration::from_secs(20), test)).expect("timed out");
}

fn free_ports() -> ConnectionInfo {
    let listeners: Vec<_> = (0..5)
        .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    let port = |index: usize| listeners[index].local_addr().unwrap().port();

    ConnectionInfo {
        ip: "127.0.0.1".into(),
        transport: Transport::TCP,
        shell_port: port(0),
        iopub_port: port(1),
        stdin_port: port(2),
        control_port: port(3),
        hb_port: port(4),
        key: "key".into(),
        signature_scheme: "hmac-sha256".into(),
        kernel_name: None,
    }
}

async fn client_shell(info: &ConnectionInfo) -> ClientShellConnection {
    let identity = peer_identity_for_session(SESSION).unwrap();
    create_client_shell_connection_with_identity(info, SESSION, identity)
        .await
        .unwrap()
}

fn request() -> JupyterMessage {
    KernelInfoRequest {}.into()
}

fn reply_to(request: &JupyterMessage) -> JupyterMessage {
    KernelInfoRequest {}.as_child_of(request)
}

fn not_connected<T>(result: Result<T>) -> bool {
    matches!(result, Err(RuntimeError::ZmqError(ZmqError::NotConnected)))
}

#[test]
fn client_waits_for_the_kernel() {
    let info = free_ports();
    let kernel = async {
        within(Duration::from_millis(200), std::future::pending::<()>()).await;
        create_kernel_shell_connection(&info, "kernel").await
    };

    run(async {
        let (mut client, kernel) = join(client_shell(&info), kernel).await;
        let mut kernel = kernel.unwrap();
        client.send(request()).await.unwrap();

        let received = kernel.read().await.unwrap();
        assert_eq!(received.zmq_identities, [SESSION]);
        kernel.send(reply_to(&received)).await.unwrap();
        client.read().await.unwrap();
    });
}

#[test]
fn close_sends_what_is_queued() {
    let info = free_ports();

    run(async {
        let mut kernel = create_kernel_shell_connection(&info, "kernel")
            .await
            .unwrap();
        let mut client = client_shell(&info).await;
        client.send(request()).await.unwrap();

        let received = kernel.read().await.unwrap();
        let mut reply = reply_to(&received);
        reply.buffers = vec![Bytes::from(vec![0; 10_000_000])];
        kernel.send(reply).await.unwrap();
        kernel.close().await.unwrap();

        let reply = client.read().await.unwrap();
        assert_eq!(reply.buffers[0].len(), 10_000_000);
    });
}

#[test]
fn sending_needs_a_kernel() {
    let info = free_ports();

    run(async {
        let kernel = create_kernel_shell_connection(&info, "kernel")
            .await
            .unwrap();
        let (mut client, _reader) = client_shell(&info).await.split();
        client.send(request()).await.unwrap();

        kernel.close().await.unwrap();
        while client.send(request()).await.is_ok() {}
        assert!(not_connected(client.send(request()).await));

        // The connection reaches a kernel that starts at the same address.
        let mut kernel = create_kernel_shell_connection(&info, "kernel")
            .await
            .unwrap();
        while client.send(request()).await.is_err() {}
        kernel.read().await.unwrap();
    });
}

#[test]
fn replying_needs_the_client() {
    let info = free_ports();

    run(async {
        let mut kernel = create_kernel_shell_connection(&info, "kernel")
            .await
            .unwrap();
        let mut client = client_shell(&info).await;
        client.send(request()).await.unwrap();
        let received = kernel.read().await.unwrap();

        client.close().await.unwrap();
        while kernel.send(reply_to(&received)).await.is_ok() {}
        assert!(not_connected(kernel.send(reply_to(&received)).await));
    });
}

#[test]
fn heartbeat_reports_a_lost_kernel() {
    let info = free_ports();

    run(async {
        let mut kernel = create_kernel_heartbeat_connection(&info).await.unwrap();
        let mut client = create_client_heartbeat_connection(&info).await.unwrap();
        let (answered, alive) = join(kernel.single_heartbeat(), client.single_heartbeat()).await;
        answered.unwrap();
        alive.unwrap();

        // The kernel ends while the client waits.
        let end = async {
            within(Duration::from_millis(100), std::future::pending::<()>()).await;
            kernel.socket.close().await.unwrap();
        };
        let ((), alive) = join(end, client.single_heartbeat()).await;
        assert!(not_connected(alive));
        assert!(not_connected(client.single_heartbeat().await));

        let mut kernel = create_kernel_heartbeat_connection(&info).await.unwrap();
        let answer = pin!(async { while kernel.single_heartbeat().await.is_ok() {} });
        let alive = pin!(async { while client.single_heartbeat().await.is_err() {} });
        select(answer, alive).await;
    });
}

#[test]
fn heartbeat_works_after_a_timeout() {
    let info = free_ports();

    run(async {
        let mut kernel = create_kernel_heartbeat_connection(&info).await.unwrap();
        let mut client = create_client_heartbeat_connection(&info).await.unwrap();

        for _ in 0..2 {
            let limit = Duration::from_millis(100);
            let alive = within(limit, client.single_heartbeat()).await;
            assert!(alive.is_none(), "{alive:?}");
        }

        for _ in 0..2 {
            let (answered, alive) =
                join(kernel.single_heartbeat(), client.single_heartbeat()).await;
            answered.unwrap();
            alive.unwrap();
        }
    });
}

#[test]
fn every_client_gets_its_own_subscription_event() {
    let info = free_ports();

    run(async {
        let mut kernel = create_kernel_iopub_xpub_connection(&info, "kernel")
            .await
            .unwrap();
        let mut clients = vec![];

        for _ in 0..2 {
            clients.push(
                create_client_iopub_connection(&info, "", SESSION)
                    .await
                    .unwrap(),
            );
            assert_eq!(
                kernel.recv_subscription().await.unwrap(),
                SubscriptionEvent::Subscribe(String::new())
            );
        }
    });
}

#[test]
fn slow_client_gets_all_output() {
    const LINES: usize = 10_000;
    let text = "x".repeat(2000);
    let info = free_ports();

    run(async {
        let mut kernel = create_kernel_iopub_xpub_connection(&info, "kernel")
            .await
            .unwrap();
        let mut client = create_client_iopub_connection(&info, "", SESSION)
            .await
            .unwrap();
        kernel.recv_subscription().await.unwrap();

        for line in 0..LINES {
            let output = StreamContent::stdout(&format!("{line} {text}"));
            kernel.send(output.into()).await.unwrap();
        }

        for line in 0..LINES {
            let JupyterMessageContent::StreamContent(output) = client.read().await.unwrap().content
            else {
                panic!("not a stream");
            };
            assert_eq!(output.text, format!("{line} {text}"));
        }
    });
}

#[test]
fn message_with_many_buffers() {
    let info = free_ports();

    run(async {
        let mut kernel = create_kernel_shell_connection(&info, "kernel")
            .await
            .unwrap();
        let mut client = client_shell(&info).await;

        let mut message: JupyterMessage = ExecuteRequest::new("1".into()).into();
        message.buffers = (0..3000)
            .map(|index: usize| index.to_string().into())
            .collect();
        client.send(message.clone()).await.unwrap();

        assert_eq!(kernel.read().await.unwrap().buffers, message.buffers);
    });
}

#[cfg(unix)]
#[test]
fn ipc_transport() {
    let info = ConnectionInfo {
        transport: Transport::IPC,
        ip: std::env::temp_dir()
            .join(format!("jupyter-zmq-client-{}", std::process::id()))
            .display()
            .to_string(),
        ..free_ports()
    };

    run(async {
        let mut kernel = create_kernel_shell_connection(&info, "kernel")
            .await
            .unwrap();
        let mut client = client_shell(&info).await;
        client.send(request()).await.unwrap();
        kernel.read().await.unwrap();
        kernel.close().await.unwrap();
    });
}
