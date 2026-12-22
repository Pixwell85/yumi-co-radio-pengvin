// SPDX-License-Identifier: GPL-3.0-or-later
fn main() {
    for path in ["backend", "include", "shared"] {
        println!("cargo:rerun-if-changed={path}");
    }
    cc::Build::new()
        .cpp(true)
        .std("c++20")
        .pic(true)
        .include("include")
        .include("shared")
        .flag("-fvisibility=hidden")
        .warnings_into_errors(true)
        .file("backend/mix.cpp")
        .file("backend/personal.cpp")
        .compile("radio_backend");
}
