use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
    time::Instant,
};

use waldo_endpoints::{X11DeadlineStream, connect_local_socket};
use x11rb::{
    connection::Connection,
    protocol::xproto::{ConfigureWindowAux, ConnectionExt, MapState, WindowClass},
    rust_connection::{DefaultStream, RustConnection},
};

use crate::DesktopSpec;

const X_AUTH_PROTOCOL: &[u8] = b"MIT-MAGIC-COOKIE-1";

pub(super) fn write_authority(path: &Path) -> io::Result<[u8; 16]> {
    let mut cookie = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut cookie)?;
    let mut file = File::create(path)?;
    // FamilyWild matches the display number Xvfb chooses via -displayfd
    // and the local transport Niri uses. The cookie is unique to this Xvfb.
    file.write_all(&u16::MAX.to_be_bytes())?;
    for field in [b"".as_slice(), b"", X_AUTH_PROTOCOL, &cookie] {
        file.write_all(&(field.len() as u16).to_be_bytes())?;
        file.write_all(field)?;
    }
    Ok(cookie)
}

pub(super) fn resize_compositor_window(
    display: u32,
    cookie: [u8; 16],
    spec: &DesktopSpec,
    deadline: Instant,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = format!("/tmp/.X11-unix/X{display}");
    let stream = connect_local_socket(Path::new(&path), deadline)?;
    let (stream, _) = DefaultStream::from_unix_stream(stream)?;
    let connection = RustConnection::connect_to_stream_with_auth_info(
        X11DeadlineStream::new(stream, deadline),
        0,
        X_AUTH_PROTOCOL.to_vec(),
        cookie.to_vec(),
    )?;
    let root = connection.setup().roots[0].root;
    // Xvfb's screen size is independent of the windowed compositor's
    // initial window size. The compositor owns the only visible X window
    // on this display, whose dimensions determine its Wayland output.
    let windows = connection.query_tree(root)?.reply()?.children;
    for window in windows {
        let attributes = connection.get_window_attributes(window)?.reply()?;
        if attributes.class == WindowClass::INPUT_OUTPUT
            && attributes.map_state == MapState::VIEWABLE
        {
            connection
                .configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .width(spec.output_width)
                        .height(spec.output_height),
                )?
                .check()?;
            return Ok(());
        }
    }
    Err(io::Error::other("the compositor did not map an X window").into())
}
