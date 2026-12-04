use std::time::Instant;

use waldo_endpoints::{DesktopEndpoints, wayland_wait::read_registry};
use waldo_protocol::ProtocolAdvertisement;

use crate::InspectionError;

pub(crate) fn advertised_protocols(
    endpoints: &DesktopEndpoints,
    deadline: Instant,
) -> Result<Vec<ProtocolAdvertisement>, InspectionError> {
    let connection = endpoints
        .connect_wayland_until(deadline)
        .map_err(|error| InspectionError::WaylandConnect(error.to_string()))?;
    let (_, globals) = read_registry(&connection, deadline)
        .map_err(|error| InspectionError::WaylandRegistry(error.to_string()))?;
    let mut protocols = globals
        .into_iter()
        .map(|global| ProtocolAdvertisement {
            interface: global.interface,
            version: global.version,
        })
        .collect::<Vec<_>>();
    protocols.sort_by(|left, right| left.interface.cmp(&right.interface));
    Ok(protocols)
}
