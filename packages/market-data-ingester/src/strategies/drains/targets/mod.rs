mod filesystem;
pub(crate) use filesystem::FilesystemDrainTarget;

mod s3;
pub(crate) use s3::S3DrainTarget;

#[cfg(test)]
mod s3_tests;
