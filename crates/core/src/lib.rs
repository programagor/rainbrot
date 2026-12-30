//! The rainbrot pipeline, one module per stage:
//! beam -> kernel -> camera (4D) -> photons -> camera (3D) -> photons -> emulsion -> canvas.

pub mod animation;
pub mod beam;
pub mod camera;
pub mod canvas;
pub mod develop;
pub mod emulsion;
pub mod fixed;
pub mod kernel;
pub mod lens;
pub mod project;
pub mod render;
pub mod rng;
pub mod scene;
