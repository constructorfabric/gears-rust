use toolkit_odata_macros::Projection;

struct User {
    name: String,
    age: Option<u64>,
}

toolkit_odata::selectable_fields! {
    struct UserFields of User {
        name: String = "name" => name;
        age: Option<u64> = "age" => age;
    }
}

#[derive(Projection)]
#[projection(of = UserFields)]
struct Summary {
    name: u64,
}

#[derive(Projection)]
#[projection(of = UserFields)]
struct NotNullable {
    age: u64,
}

fn main() {}
