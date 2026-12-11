//! Generated gRPC bindings for the Android Emulator control plane (protos ship with the emulator).
#![allow(clippy::all, missing_docs, dead_code)]

pub mod android {
    pub mod emulation {
        pub mod control {
            tonic::include_proto!("android.emulation.control");
        }
    }
}

pub mod emulator_snapshot {
    tonic::include_proto!("emulator_snapshot");
}

pub use android::emulation::control as ctl;
