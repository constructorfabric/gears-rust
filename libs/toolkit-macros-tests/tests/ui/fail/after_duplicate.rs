use toolkit_macros::gear;

#[gear(name = "x", after = ["tenant-resolver", "tenant-resolver"])]
pub struct X;

fn main() {}
