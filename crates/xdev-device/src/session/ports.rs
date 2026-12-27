//! Services which listen on numeric device ports can also use the tunnel.
use super::{Connections, Tunnel};
use idevice::{
    Idevice, IdeviceError,
    pairing_file::PairingFile,
    provider::{IdeviceProvider, RsdProvider as _},
};
use std::pin::Pin;

impl IdeviceProvider for Connections {
    fn connect(
        &self,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<Idevice, IdeviceError>> + Send>> {
        let mut transport = self.clone();
        Box::pin(async move {
            let stream = transport.connect_to_service_port(port).await?;
            Ok(Idevice::new(stream, "xdev-device"))
        })
    }
    fn label(&self) -> &'static str {
        "xdev-device"
    }
    fn get_pairing_file(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<PairingFile, IdeviceError>> + Send>> {
        Box::pin(async { Err(IdeviceError::InvalidHostID) })
    }
}

impl std::fmt::Debug for Tunnel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tunnel")
            .field("service_count", &self.directory.services.len())
            .finish_non_exhaustive()
    }
}
