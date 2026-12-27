//! Bounded source rasters and their composition.
//!
//! WIC decodes opened source files on the Scan worker into opaque top-down RGBA. bmp holds that raster type, its area-averaging thumbnail and canonical 24-bit BMP export. edit renders non-destructive crop, tone and caption recipes.
pub mod bmp;
pub mod wic;
pub(crate) mod edit;