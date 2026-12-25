use toolkit_odata_macros::Projection;

struct User {
    name: String,
}

toolkit_odata::selectable_fields! {
    struct UserFields of User {
        name: String = "name" => name;
    }
}

#[derive(Projection)]
#[projection(of = UserFields)]
struct Empty {}

#[derive(Projection)]
struct NoSource {
    name: String,
}

#[derive(Projection)]
#[projection(of = UserFields, of = UserFields)]
struct TwoSources {
    name: String,
}

#[derive(Projection)]
#[projection(of = UserFields)]
struct Generic<T> {
    name: T,
}

#[derive(Projection)]
#[projection(of = UserFields)]
enum NotAStruct {
    Name,
}

fn main() {}
