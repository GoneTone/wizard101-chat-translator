//! 同時連一個主機名稱解析出的所有位址，用最先連上的那個。

use std::io;
use std::net::SocketAddr;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio::net::TcpStream;

/// 所有位址都連不上：`error` 是第一個位址（依解析順序）的錯誤。
#[derive(Debug)]
pub struct ConnectError {
    pub error: io::Error,
    /// 至少一個位址、且全部都被拒絕連線。
    pub all_refused: bool,
}

/// 同時連每個位址，回最先連上的（其餘取消）。
pub async fn connect_first(addrs: &[SocketAddr]) -> Result<TcpStream, ConnectError> {
    let mut pending: FuturesUnordered<_> = addrs
        .iter()
        .enumerate()
        .map(|(i, &addr)| async move { (i, TcpStream::connect(addr).await) })
        .collect();
    let mut errors = Vec::new();
    while let Some((i, result)) = pending.next().await {
        match result {
            Ok(stream) => return Ok(stream),
            Err(e) => errors.push((i, e)),
        }
    }
    let all_refused = !errors.is_empty()
        && errors
            .iter()
            .all(|(_, e)| e.kind() == io::ErrorKind::ConnectionRefused);
    let error = errors.into_iter().min_by_key(|(i, _)| *i).map_or_else(
        || io::Error::new(io::ErrorKind::AddrNotAvailable, "no address to connect to"),
        |(_, e)| e,
    );
    Err(ConnectError { error, all_refused })
}

/// 解析 `addr`（`host:port`）後同時連所有位址；解析失敗時 `all_refused` 為 `false`。
pub async fn connect_any(addr: &str) -> Result<TcpStream, ConnectError> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host(addr)
        .await
        .map_err(|error| ConnectError {
            error,
            all_refused: false,
        })?
        .collect();
    connect_first(&addrs).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// 綁定後立刻放掉的本機埠：連過去會被拒絕。
    fn closed_addr() -> SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    }

    #[tokio::test]
    async fn every_address_refused_is_all_refused() {
        let err = connect_first(&[closed_addr(), closed_addr()])
            .await
            .unwrap_err();
        assert!(err.all_refused);
        assert_eq!(err.error.kind(), std::io::ErrorKind::ConnectionRefused);
    }

    #[tokio::test]
    async fn one_open_address_is_enough() {
        let open = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addrs = [closed_addr(), open.local_addr().unwrap()];
        let stream = connect_first(&addrs).await.unwrap();
        assert_eq!(stream.peer_addr().unwrap(), addrs[1]);
    }

    #[tokio::test]
    async fn no_addresses_is_not_refused() {
        assert!(!connect_first(&[]).await.unwrap_err().all_refused);
    }

    #[tokio::test]
    async fn an_unreachable_address_is_not_refused() {
        // 不可路由的位址：逾時或其他錯誤都不能算拒絕
        let addrs = ["10.255.255.1:12000".parse().unwrap()];
        let result = tokio::time::timeout(Duration::from_millis(200), connect_first(&addrs)).await;
        assert!(!matches!(result, Ok(Err(e)) if e.all_refused));
    }

    #[tokio::test]
    async fn an_unresolvable_host_is_not_refused() {
        assert!(
            !connect_any("host.invalid:12000")
                .await
                .unwrap_err()
                .all_refused
        );
    }
}
