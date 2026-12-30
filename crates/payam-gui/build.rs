fn main() {
    glib_build_tools::compile_resources(
        &["../../data"],
        "../../data/payam.gresource.xml",
        "payam.gresource",
    );
}
