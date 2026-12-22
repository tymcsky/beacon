//! What Beacon does its own way on a computer: the tray, the overlay,
//! updates, the window.
//!
//! The rest of the app calls the functions here and doesn't need to know
//! where it runs.

mod desktop;
pub use desktop::*;
