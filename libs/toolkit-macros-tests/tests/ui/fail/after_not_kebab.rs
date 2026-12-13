use toolkit_macros::gear;

#[gear(name = "x", after = ["tenant_resolver"])]
pub struct X;

fn main() {}
