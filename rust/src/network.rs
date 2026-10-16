//! Small, read-only IPv4 probes along the configured SMB path. No speed test.
use crate::config::Config;
use anyhow::{Result, ensure};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    mem::size_of,
    net::{IpAddr, Ipv4Addr, ToSocketAddrs},
    ptr::null,
};
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE},
    NetworkManagement::IpHelper::*,
};

const MAX_TARGETS: usize = 4;
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Path {
    pub targets: Vec<Ipv4Addr>,
    pub route_key: Vec<u32>,
    pub gateway: Option<Ipv4Addr>,
    pub complete: bool,
    pub profile_key: Option<String>,
}
pub struct Probe {
    handle: HANDLE,
    reply: [u64; 64],
    table: Box<[u64]>,
}
impl Probe {
    pub fn new() -> Result<Self> {
        let handle = unsafe { IcmpCreateFile() };
        ensure!(
            handle != INVALID_HANDLE_VALUE,
            "ICMP unavailable: {}",
            std::io::Error::last_os_error()
        );
        Ok(Self {
            handle,
            reply: [0; 64],
            table: vec![0; 8192].into_boxed_slice(),
        })
    }
    pub fn echo(&mut self, ip: Ipv4Addr) -> Option<f64> {
        let data = *b"SteadySy";
        self.reply.fill(0);
        let count = unsafe {
            IcmpSendEcho(
                self.handle,
                address(ip),
                data.as_ptr().cast(),
                data.len() as u16,
                null(),
                self.reply.as_mut_ptr().cast(),
                size_of_val(&self.reply) as u32,
                200,
            )
        };
        if count == 0 {
            return None;
        }
        // The aligned owned buffer is larger than ICMP_ECHO_REPLY plus the
        // echoed payload and eight extra bytes required by the Windows API.
        let reply = unsafe { &*self.reply.as_ptr().cast::<ICMP_ECHO_REPLY>() };
        (reply.Status == 0 && reply.Address == address(ip)).then_some(reply.RoundTripTime as f64)
    }
    pub fn path(&mut self, config: &Config) -> Path {
        let mut targets = BTreeSet::new();
        let mut complete = true;
        let hosts = config
            .mappings
            .iter()
            .filter_map(|m| unc_host(&m.remote))
            .collect::<BTreeSet<_>>();
        if hosts.is_empty() {
            complete = false;
        }
        for host in hosts.iter().take(MAX_TARGETS + 1) {
            let mut found = false;
            if let Ok(addresses) = (*host, 445).to_socket_addrs() {
                for ip in addresses.map(|a| a.ip()) {
                    match ip {
                        IpAddr::V4(v4) if !v4.is_unspecified() => {
                            targets.insert(v4);
                            found = true;
                        }
                        // Without observing an IPv6 path, do not increase its
                        // rate based solely on a possibly different IPv4 path.
                        IpAddr::V6(_) => complete = false,
                        _ => (),
                    }
                }
            }
            complete &= found;
        }
        complete &= hosts.len() <= MAX_TARGETS && targets.len() <= MAX_TARGETS;
        let targets = targets.into_iter().take(MAX_TARGETS).collect::<Vec<_>>();
        // This only looks up a route; it sends no traffic to a public service.
        let underlay = route(Ipv4Addr::new(1, 1, 1, 1));
        let gateway = underlay
            .as_ref()
            .and_then(|r| (r.dwForwardNextHop != 0).then(|| ip(r.dwForwardNextHop)));
        let mut key = Vec::with_capacity(24);
        let mut profile_key = None;
        if let Some(r) = underlay {
            key.extend([r.dwForwardIfIndex, r.dwForwardNextHop]);
            if let Some(mac) = self.gateway_identity(&r, &mut key) {
                let mut interface = MIB_IF_ROW2 {
                    InterfaceIndex: r.dwForwardIfIndex,
                    ..Default::default()
                };
                if unsafe { GetIfEntry2(&mut interface) } == 0 && complete {
                    // Adapter indices may change after reboot. Persist a digest
                    // of stable interface identity, gateway and ordered NAS IPs.
                    let guid = interface.InterfaceGuid;
                    let mut hash = Sha256::new();
                    hash.update(b"SteadySync/network/v1");
                    hash.update(guid.data1.to_le_bytes());
                    hash.update(guid.data2.to_le_bytes());
                    hash.update(guid.data3.to_le_bytes());
                    hash.update(guid.data4);
                    hash.update(r.dwForwardNextHop.to_ne_bytes());
                    hash.update(mac);
                    for target in &targets {
                        hash.update(target.octets());
                    }
                    profile_key = Some(format!("{:x}", hash.finalize()));
                }
            }
        } else {
            complete = false;
        }
        for target in &targets {
            key.push(address(*target));
            if let Some(r) = route(*target) {
                key.extend([r.dwForwardIfIndex, r.dwForwardNextHop]);
            } else {
                complete = false;
            }
        }
        Path {
            targets,
            route_key: key,
            gateway,
            complete,
            profile_key: if complete { profile_key } else { None },
        }
    }
    fn gateway_identity(
        &mut self,
        route: &MIB_IPFORWARDROW,
        key: &mut Vec<u32>,
    ) -> Option<[u8; 8]> {
        let mut bytes = size_of_val(&*self.table) as u32;
        if unsafe { GetIpNetTable(self.table.as_mut_ptr().cast(), &mut bytes, 0) } != 0 {
            return None;
        }
        let table = self.table.as_ptr().cast::<MIB_IPNETTABLE>();
        let count = unsafe { (*table).dwNumEntries } as usize;
        let offset = std::mem::offset_of!(MIB_IPNETTABLE, table);
        if count > (bytes as usize).saturating_sub(offset) / size_of::<MIB_IPNETROW_LH>() {
            return None;
        }
        let rows = unsafe {
            std::slice::from_raw_parts(
                std::ptr::addr_of!((*table).table).cast::<MIB_IPNETROW_LH>(),
                count,
            )
        };
        if let Some(row) = rows.iter().find(|row| {
            row.dwIndex == route.dwForwardIfIndex && row.dwAddr == route.dwForwardNextHop
        }) {
            key.push(row.dwPhysAddrLen);
            let mut mac = [0; 8];
            let length = (row.dwPhysAddrLen as usize).min(mac.len());
            if length < 6 {
                return None;
            }
            mac[..length].copy_from_slice(&row.bPhysAddr[..length]);
            for chunk in mac.chunks_exact(4) {
                key.push(u32::from_ne_bytes(chunk.try_into().unwrap()));
            }
            return Some(mac);
        }
        None
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        unsafe { IcmpCloseHandle(self.handle) };
    }
}
fn address(ip: Ipv4Addr) -> u32 {
    u32::from_ne_bytes(ip.octets())
}
fn ip(address: u32) -> Ipv4Addr {
    Ipv4Addr::from(address.to_ne_bytes())
}
fn route(target: Ipv4Addr) -> Option<MIB_IPFORWARDROW> {
    let mut row = MIB_IPFORWARDROW::default();
    (unsafe { GetBestRoute(address(target), 0, &mut row) } == 0).then_some(row)
}
pub fn unc_host(path: &str) -> Option<&str> {
    let path = path
        .strip_prefix("\\\\?\\UNC\\")
        .or_else(|| path.strip_prefix("\\\\"))?;
    path.split('\\').next().filter(|s| !s.is_empty())
}
pub fn diagnose(config: &Config) -> Result<()> {
    let mut probe = Probe::new()?;
    let path = probe.path(config);
    let samples = path
        .targets
        .iter()
        .map(|target| {
            serde_json::json!({
                "address": target, "round_trip_ms": probe.echo(*target)
            })
        })
        .collect::<Vec<_>>();
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "path": path, "samples": samples,
            "fixed_ceiling_mib_s": if config.settings.adaptive_bandwidth { None } else { Some(config.settings.max_megabytes_per_second) },
            "adaptive_enabled": config.settings.adaptive_bandwidth,
            "note": "Read-only ICMP and route checks; no NAS files are opened or changed."
        }))?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unc_paths_and_native_loopback_probe() {
        assert_eq!(unc_host("\\\\nas\\backup\\C\\"), Some("nas"));
        assert_eq!(unc_host("\\\\?\\UNC\\nas\\backup\\"), Some("nas"));
        assert_eq!(unc_host("D:\\backup\\"), None);
        assert!(Probe::new().unwrap().echo(Ipv4Addr::LOCALHOST).is_some());
    }
}
