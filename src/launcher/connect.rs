//! 同時連一個主機名稱解析出的所有位址，用最先連上的那個。

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio::net::TcpStream;

/// 所有位址都連不上。
#[derive(Debug)]
pub struct ConnectError {
    /// 第一個位址（依解析順序）的錯誤；解析失敗或沒有位址時是那個錯誤。
    pub error: io::Error,
    /// 每個位址的錯誤種類，依解析順序。
    pub failures: Vec<(SocketAddr, io::ErrorKind)>,
    /// 至少一個位址、且全部都被拒絕連線。
    pub all_refused: bool,
}

impl ConnectError {
    fn unresolved(error: io::Error) -> Self {
        Self {
            error,
            failures: Vec::new(),
            all_refused: false,
        }
    }
}

/// 同時連每個位址，回最先連上的（其餘取消）；`timeout` 是每個位址各自的上限。
pub async fn connect_first(
    addrs: &[SocketAddr],
    timeout: Option<Duration>,
) -> Result<TcpStream, ConnectError> {
    let connect = |addr| async move {
        let Some(limit) = timeout else {
            return TcpStream::connect(addr).await;
        };
        tokio::time::timeout(limit, TcpStream::connect(addr))
            .await
            .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
    };
    let mut pending: FuturesUnordered<_> = addrs
        .iter()
        .enumerate()
        .map(|(i, &addr)| async move { (i, connect(addr).await) })
        .collect();
    let mut errors = Vec::new();
    while let Some((i, result)) = pending.next().await {
        match result {
            Ok(stream) => return Ok(stream),
            Err(e) => errors.push((i, e)),
        }
    }
    errors.sort_by_key(|(i, _)| *i);
    let failures: Vec<_> = errors.iter().map(|(i, e)| (addrs[*i], e.kind())).collect();
    let all_refused = !failures.is_empty()
        && failures
            .iter()
            .all(|(_, kind)| *kind == io::ErrorKind::ConnectionRefused);
    let Some((_, error)) = errors.into_iter().next() else {
        let none = io::Error::new(io::ErrorKind::AddrNotAvailable, "no address to connect to");
        return Err(ConnectError::unresolved(none));
    };
    Err(ConnectError {
        error,
        failures,
        all_refused,
    })
}

/// 解析 `addr`（`host:port`）後同時連所有位址；解析失敗時 `all_refused` 為 `false`。
pub async fn connect_any(addr: &str, timeout: Option<Duration>) -> Result<TcpStream, ConnectError> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host(addr)
        .await
        .map_err(ConnectError::unresolved)?
        .collect();
    connect_first(&addrs, timeout).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 綁定後立刻放掉的本機埠：連過去會被拒絕。
    fn closed_addr() -> SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    }

    #[tokio::test]
    async fn every_address_refused_is_all_refused() {
        let err = connect_first(&[closed_addr(), closed_addr()], None)
            .await
            .unwrap_err();
        assert!(err.all_refused);
        assert_eq!(err.error.kind(), io::ErrorKind::ConnectionRefused);
    }

    /// 每個位址的結果依解析順序列出，log 才看得出是哪幾台。
    #[tokio::test]
    async fn failures_list_every_address_in_order() {
        let addrs = [closed_addr(), closed_addr()];
        let err = connect_first(&addrs, None).await.unwrap_err();
        assert_eq!(
            err.failures,
            addrs.map(|a| (a, io::ErrorKind::ConnectionRefused))
        );
    }

    #[tokio::test]
    async fn one_open_address_is_enough() {
        let open = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addrs = [closed_addr(), open.local_addr().unwrap()];
        let stream = connect_first(&addrs, None).await.unwrap();
        assert_eq!(stream.peer_addr().unwrap(), addrs[1]);
    }

    #[tokio::test]
    async fn no_addresses_is_not_refused() {
        assert!(!connect_first(&[], None).await.unwrap_err().all_refused);
    }

    /// 每個位址各自逾時：卡住的位址照樣列出結果，整體不算拒絕。
    #[tokio::test]
    async fn a_stalled_address_is_listed_and_not_refused() {
        // 不可路由的位址：逾時或其他錯誤都不能算拒絕；本機被拒在 Windows 上約 2 秒才回
        let addrs = [closed_addr(), "10.255.255.1:12000".parse().unwrap()];
        let err = connect_first(&addrs, Some(Duration::from_secs(4)))
            .await
            .unwrap_err();
        assert!(!err.all_refused);
        assert_eq!(
            err.failures[0],
            (addrs[0], io::ErrorKind::ConnectionRefused)
        );
        assert_eq!(err.failures[1].0, addrs[1]);
        assert_ne!(err.failures[1].1, io::ErrorKind::ConnectionRefused);
    }

    #[tokio::test]
    async fn an_unresolvable_host_is_not_refused() {
        let timeout = Some(Duration::from_secs(1));
        let err = connect_any("host.invalid:12000", timeout)
            .await
            .unwrap_err();
        assert!(!err.all_refused);
    }
}
