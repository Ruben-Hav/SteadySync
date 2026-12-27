fn main() {
    println!("cargo:rerun-if-changed=../assets/steadysync.ico");
    let mut resource = winresource::WindowsResource::new();
    resource.set("ProductName", "SteadySync");
    resource.set("FileDescription", "SteadySync");
    resource.set_icon("../assets/steadysync.ico");
    resource.compile().expect("embed Windows resources");
}
