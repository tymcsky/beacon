//! What Beacon does its own way on a computer (the tray, the overlay,
//! updates, the window) and on a phone.
//!
//! The rest of the app calls the functions here and doesn't need to know
//! where it runs: [`desktop`] and [`phone`] have the same ones.

#[cfg(desktop)]
mod desktop;
#[cfg(mobile)]
mod phone;

#[cfg(desktop)]
pub use desktop::*;
#[cfg(mobile)]
pub use phone::*;
