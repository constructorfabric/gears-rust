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
struct Summary {
    nmae: String,
}

fn main() {}
