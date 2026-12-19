//! Which protocol gives the window its role, and what role.

use std::fmt;
use std::str::FromStr;

/// A shell: what gives a surface a role, and so has it shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Shell {
    /// The one that fits what the compositor offers and what was asked:
    /// ivi-shell with a surface ID given; AGL's for a role other than a
    /// window's; then the simple shell, xdg-shell and ivi-shell, the first
    /// there is.
    ///
    /// AGL's is not taken for a window: a compositor has one client at a
    /// time on it, the one that manages the screen, which an application
    /// taking it would lock out.
    #[default]
    Auto,
    /// `xdg_wm_base`: a desktop's, and most compositors'.
    Xdg,
    /// `agl_shell` beside `xdg_wm_base`: Automotive Grade Linux's, for the
    /// surface that is an output's background or a panel on its edge.
    Agl,
    /// `ivi_application`: Weston's ivi-shell. A surface is known by an ID
    /// the system's integrator gives it, and a controller lays it out.
    Ivi,
    /// `wl_simple_shell`: RDK's, on Westeros. The client lays itself out.
    Simple,
}

impl Shell {
    /// The name it is asked for by, and said as.
    pub fn name(self) -> &'static str {
        match self {
            Shell::Auto => "auto",
            Shell::Xdg => "xdg",
            Shell::Agl => "agl",
            Shell::Ivi => "ivi",
            Shell::Simple => "simple",
        }
    }
}

impl fmt::Display for Shell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Not a name of one.
#[derive(Debug, PartialEq, Eq)]
pub struct Unknown;

impl FromStr for Shell {
    type Err = Unknown;

    fn from_str(name: &str) -> Result<Shell, Unknown> {
        [
            Shell::Auto,
            Shell::Xdg,
            Shell::Agl,
            Shell::Ivi,
            Shell::Simple,
        ]
        .into_iter()
        .find(|s| s.name() == name)
        .ok_or(Unknown)
    }
}

/// What the surface is to its output. All but [`Role::Window`] are AGL's
/// shell's alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Role {
    /// An application's window.
    #[default]
    Window,
    /// Behind every application, the size of the output: the home screen.
    Background,
    /// Along an edge of the output, where applications do not cover it. The
    /// compositor says how long the edge is; how deep the panel is, is the
    /// size it was opened at.
    PanelTop,
    PanelBottom,
    PanelLeft,
    PanelRight,
}

impl FromStr for Role {
    type Err = Unknown;

    fn from_str(name: &str) -> Result<Role, Unknown> {
        Ok(match name {
            "window" => Role::Window,
            "background" => Role::Background,
            "panel-top" => Role::PanelTop,
            "panel-bottom" => Role::PanelBottom,
            "panel-left" => Role::PanelLeft,
            "panel-right" => Role::PanelRight,
            _ => return Err(Unknown),
        })
    }
}

/// A part of an output, in its logical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// What a compositor offers of them.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Offered {
    pub xdg: bool,
    pub agl: bool,
    pub ivi: bool,
    pub simple: bool,
}

/// The shell to take, never [`Shell::Auto`], and the role on it, or why
/// there is none. With no role asked for, AGL's shell is asked for by name
/// for its background, and any other for a window.
pub(crate) fn choose(
    asked: Shell,
    role: Option<Role>,
    ivi_id: Option<u32>,
    offered: Offered,
) -> Result<(Shell, Role), String> {
    let role = role.unwrap_or(if asked == Shell::Agl {
        Role::Background
    } else {
        Role::Window
    });
    let shell = match asked {
        // A window is xdg-shell's on AGL too, and leaves its shell free.
        Shell::Agl if role == Role::Window => Shell::Xdg,
        Shell::Auto if ivi_id.is_some() => Shell::Ivi,
        Shell::Auto if role != Role::Window => Shell::Agl,
        Shell::Auto if offered.simple => Shell::Simple,
        Shell::Auto if offered.xdg => Shell::Xdg,
        Shell::Auto if offered.ivi => Shell::Ivi,
        Shell::Auto => {
            return Err("the compositor offers no shell known here: not xdg-shell, \
                 AGL's, ivi-shell or the simple shell"
                .into())
        }
        named => named,
    };
    let missing = match shell {
        Shell::Xdg if !offered.xdg => "xdg_wm_base",
        Shell::Agl if !offered.agl => "agl_shell",
        // The role AGL's shell manages is one xdg-shell gave.
        Shell::Agl if !offered.xdg => "xdg_wm_base",
        Shell::Ivi if !offered.ivi => "ivi_application",
        Shell::Simple if !offered.simple => "wl_simple_shell",
        _ => "",
    };
    if !missing.is_empty() {
        return Err(format!(
            "the {shell} shell: the compositor does not offer {missing}"
        ));
    }
    if shell != Shell::Agl && role != Role::Window {
        return Err(format!(
            "the {shell} shell has no background and no panels: they are AGL's"
        ));
    }
    if shell == Shell::Ivi && ivi_id.is_none() {
        return Err("the ivi shell knows a surface by an ID, which must be given".into());
    }
    if shell != Shell::Ivi && ivi_id.is_some() {
        return Err(format!(
            "the {shell} shell has no surface IDs: they are ivi's"
        ));
    }
    Ok((shell, role))
}
