use toolkit_macros::gear;

#[gear(name = "x", deps = [tenant_resolver], after = ["tenant-resolver"])]
pub struct X;

fn main() {}
