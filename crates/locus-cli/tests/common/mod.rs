//! Helpers shared by the CLI integration tests (`mod common;`).
#![allow(dead_code)] // each test binary uses only a subset

use std::process::Output;

pub fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

pub fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}
