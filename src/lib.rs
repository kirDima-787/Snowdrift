#[cfg(windows)]
pub mod card;
#[cfg(windows)]
pub use card::Language;
pub mod geometry;
#[cfg(windows)]
pub mod install;
pub mod layer;
pub mod simulation;
#[cfg(any(target_os = "linux", test))]
pub mod software;
#[cfg(windows)]
pub mod update;
pub mod version;

#[cfg(test)]
mod tests;
