use toolkit_odata::Projection as _;
use toolkit_odata_macros::Projection;

struct User {
    id: uuid::Uuid,
    email: Option<String>,
}

toolkit_odata::selectable_fields! {
    struct UserFields of User {
        id: uuid::Uuid = "id" => id;
        r#type: Option<String> = "contact.email" => email, none_when_omitted;
    }
}

#[derive(Projection)]
#[projection(of = UserFields)]
struct Contact {
    r#type: Option<String>,
    id: uuid::Uuid,
}

fn main() {
    assert_eq!(Contact::SELECT, ["contact.email", "id"]);
    let user = User {
        id: uuid::Uuid::nil(),
        email: Some("a@b".to_owned()),
    };
    let contact = Contact::project(&user);
    assert_eq!((contact.id, contact.r#type), (user.id, user.email));
}
