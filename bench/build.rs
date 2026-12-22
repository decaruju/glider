fn main() {
    println!("cargo::rerun-if-changed=src/simdjson_shim.cpp");
    println!("cargo::rerun-if-changed=vendor/simdjson.cpp");
    cc::Build::new()
        .cpp(true)
        .std("c++20")
        .opt_level(3)
        .define("NDEBUG", None)
        .include("vendor")
        .files(["vendor/simdjson.cpp", "src/simdjson_shim.cpp"])
        .warnings(false)
        .compile("simdjson_shim");
}
