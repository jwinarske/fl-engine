//! The shells' protocols wayland-protocols has not, from `protocols/`.

// What the scanner writes is its own to keep.
#![allow(
    clippy::all,
    clippy::unwrap_used,
    clippy::panic,
    missing_docs,
    non_camel_case_types,
    non_upper_case_globals,
    unused
)]

/// `agl_shell`, Automotive Grade Linux's.
pub(crate) mod agl {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/agl-shell.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/agl-shell.xml");
}

/// `ivi_application`, Weston's ivi-shell's.
pub(crate) mod ivi {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/ivi-application.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/ivi-application.xml");
}

/// `wl_simple_shell`, RDK's, on Westeros.
pub(crate) mod simple {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/simple-shell.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/simple-shell.xml");
}
