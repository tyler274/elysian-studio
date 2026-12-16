//! Simt [`crate::ContourKernel`] adapter.

pub(super) fn new_kernel() -> Result<Box<dyn crate::ContourKernel>, crate::CudaError> {
    Err(crate::CudaError::Driver(
        "simt contour kernel not implemented yet".into(),
    ))
}
