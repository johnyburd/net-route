// SPDX-License-Identifier: MIT
//
// Adds a route with BOTH a gateway and an interface index (RTA_DST |
// RTA_GATEWAY | RTA_NETMASK | RTA_IFP), reads it back, and removes it.
// Uses RFC 5737 TEST-NET-2 and cleans up after itself.
//
//   route add -net 198.51.100.0/24 10.0.2.1 -iface em0   # equivalent by hand

use std::net::IpAddr;
use std::time::Duration;

use net_route::{Handle, Route};

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let gateway: IpAddr = args
        .next()
        .unwrap_or_else(|| "10.0.2.1".into())
        .parse()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let ifindex: u32 = args
        .next()
        .unwrap_or_else(|| "1".into())
        .parse()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;

    let handle = Handle::new()?;
    let route = Route::new("198.51.100.0".parse().unwrap(), 24)
        .with_gateway(gateway)
        .with_ifindex(ifindex);

    println!("add    {route:?}");
    handle.add(&route).await?;

    let found = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(r) = handle
                .list()
                .await
                .unwrap_or_default()
                .into_iter()
                .find(|r| {
                    r.destination == route.destination
                        && r.prefix == route.prefix
                        && r.gateway == Some(gateway)
                })
            {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    println!("read   {found:?}");

    println!("delete {route:?}");
    handle.delete(&route).await?;
    println!("removed again cleanly");
    Ok(())
}
