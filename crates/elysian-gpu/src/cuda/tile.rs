//! Tile [`crate::ContourKernel`] adapter.

pub(super) fn new_kernel() -> Result<Box<dyn crate::ContourKernel>, crate::CudaError> {
    Err(crate::CudaError::Driver(
        "tile contour kernel not implemented yet".into(),
    ))
}
