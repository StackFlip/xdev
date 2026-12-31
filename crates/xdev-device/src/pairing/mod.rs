//! Trust and Wi-Fi sync. Tests use simulated lockdown peers only.

pub use discovery::{Endpoint, browse};

pub use records::delete;
pub use remote::{Metadata, pair_remote, respond, verify_remote};
pub use usb::{Supervisor, pair_usb, pair_wireless};

use crate::error::{DeviceError, ErrorCode, Result};
use crate::session::{
    ConnectOptions, Network, Session, read_devices, same_udid, select, usbmuxd_address, within,
};
use idevice::{
    IdeviceError, IdeviceService, lockdown::LockdownClient, provider::TcpProvider,
    usbmuxd::Connection,
};
use std::sync::Arc;

fn missing() -> DeviceError {
    DeviceError::new(
        ErrorCode::NotPaired,
        "No readable pairing record. Unlock the device and run `xdev-device pair usb`.",
    )
}

async fn selected(options: &ConnectOptions, usb: bool) -> Result<idevice::usbmuxd::UsbmuxdDevice> {
    if options.rsd.is_some() || options.address.is_some() {
        return Err(DeviceError::invalid(
            "Use a local usbmuxd connection for this action.",
        ));
    }
    let devices = read_devices(options).await?;
    let device = select(&devices, options.udid.as_deref())?;
    if usb && device.connection_type != Connection::Usb {
        return Err(DeviceError::new(
            ErrorCode::DeviceSelection,
            "Connect the device by USB.",
        ));
    }
    Ok(device.clone())
}

/// Returns the connected devices with a local pairing record.
///
/// # Errors
/// Returns an error if the daemon cannot answer.
pub async fn list(options: &ConnectOptions) -> Result<Vec<String>> {
    let devices = read_devices(options).await?;
    let mut result = Vec::new();
    for device in devices.iter().take(256) {
        if has_record(options, &device.udid).await? {
            result.push(device.udid.clone());
        }
    }
    result.sort();
    result.dedup();
    Ok(result)
}

async fn has_record(options: &ConnectOptions, id: &str) -> Result<bool> {
    let mut daemon = within(options.timeout, usbmuxd_address(options).connect(0)).await?;
    match tokio::time::timeout(options.timeout, daemon.get_pair_record(id)).await {
        Ok(Ok(_)) => Ok(true),
        Ok(Err(IdeviceError::UnexpectedResponse(_))) => Ok(false),
        Ok(Err(_)) => Err(DeviceError::protocol("Could not read the pairing record.")),
        Err(_) => Err(IdeviceError::Timeout.into()),
    }
}

/// Reports whether usbmuxd holds a record.
///
/// # Errors
/// Returns an error on ambiguous selection or daemon failure.
pub async fn status(options: &ConnectOptions) -> Result<bool> {
    let device = selected(options, false).await?;
    has_record(options, &device.udid).await
}

/// Removes the trust relationship before deleting the local record.
///
/// # Errors
/// Returns an error if either side refuses removal.
pub async fn remove(options: &ConnectOptions) -> Result<()> {
    let device = selected(options, false).await?;
    within(options.timeout, async {
        let mut daemon = usbmuxd_address(options).connect(0).await?;
        let record = daemon
            .get_pair_record(&device.udid)
            .await
            .map_err(|_| missing())?;
        let provider = device.to_provider(usbmuxd_address(options), &options.label);
        let mut client = LockdownClient::connect(&provider).await?;
        client
            .unpair(record.host_id)
            .await
            .map_err(|_| DeviceError::new(ErrorCode::Rejected, "The device refused to unpair."))?;
        daemon.delete_pair_record(&device.udid).await?;
        Ok::<_, DeviceError>(())
    })
    .await
}

/// Reads or updates Wi-Fi sync.
///
/// # Errors
/// Returns an error when trust is missing or iOS refuses the setting.
pub async fn wifi(session: &mut Session, enable: Option<bool>) -> Result<bool> {
    const DOMAIN: Option<&str> = Some("com.apple.mobile.wireless_lockdown");
    const KEY: &str = "EnableWifiConnections";
    let mut client = session.lockdown().await?;
    if let Some(value) = enable {
        within(
            session.timeout(),
            client.set_value(KEY, value.into(), DOMAIN),
        )
        .await?;
        return Ok(value);
    }
    within(session.timeout(), client.get_value(Some(KEY), DOMAIN))
        .await?
        .as_boolean()
        .ok_or_else(|| DeviceError::protocol("Invalid Wi-Fi sync setting."))
}

pub(crate) async fn open_network(options: &ConnectOptions) -> Result<Session> {
    let id = options
        .udid
        .as_deref()
        .ok_or_else(|| DeviceError::invalid("Specify --udid for network connections."))?;
    if options.rsd.is_some() && options.address.is_some() {
        return Err(DeviceError::invalid("Choose one network transport."));
    }
    let session = if let Some(addr) = options.rsd {
        let tunnel = crate::session::direct_directory(addr).await?;
        Session::from_tunnel(tunnel, options.timeout)?
    } else if let Some(Network::UsbDirectory(addr)) = options.address {
        wireless::usb(options, id, addr).await?
    } else if let Some(Network::Wireless(endpoint)) = options.address {
        wireless::open(options, id, endpoint).await?
    } else {
        let Some(Network::Sync(addr)) = options.address else {
            return Err(DeviceError::invalid("Missing Wi-Fi address."));
        };
        if addr.port() != 62078 {
            return Err(DeviceError::invalid("Wi-Fi sync uses port 62078."));
        }
        let mut daemon = usbmuxd_address(options).connect(0).await?;
        let pairing_file = daemon.get_pair_record(id).await.map_err(|_| missing())?;
        let scope_id = match addr {
            std::net::SocketAddr::V6(v) => Some(v.scope_id()),
            std::net::SocketAddr::V4(_) => None,
        };
        let provider = TcpProvider {
            addr: addr.ip(),
            scope_id,
            pairing_file,
            label: options.label.clone(),
        };
        let mut client = LockdownClient::connect(&provider).await?;
        let actual = client.get_value(Some("UniqueDeviceID"), None).await?;
        Session::from_provider(
            Arc::new(provider),
            actual.as_string().unwrap_or_default().to_owned(),
            options.timeout,
        )
        .await?
    };
    if !same_udid(id, session.udid()) {
        return Err(DeviceError::new(
            ErrorCode::DeviceSelection,
            "The endpoint returned a different device identifier.",
        ));
    }
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeDevice, FakeUsbmuxd};

    #[tokio::test]
    async fn no_trust_prompt_during_status_or_list() {
        let mux = FakeUsbmuxd::start(&[FakeDevice::new("A", "17.4")]);
        let options = mux.options();
        assert!(!status(&options).await.unwrap());
        assert_eq!(list(&options).await.unwrap(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn routed_addresses_keep_ipv6_scope_and_require_identity() {
        let mux = FakeUsbmuxd::start(&[]);
        let mut options = mux.options();
        options.rsd = Some("[fe80::1%4]:123".parse().unwrap());
        assert_eq!(
            Session::open(&options).await.unwrap_err().code(),
            ErrorCode::InvalidArgument
        );
        assert!(selected(&options, true).await.is_err());
    }
}

mod framing;

mod discovery;
#[cfg(test)]
mod hostile;

mod records;

mod remote;

mod identity;
#[cfg(test)]
mod peer;
mod setup;
mod usb;
mod verify;
mod wire;
mod wireless;
