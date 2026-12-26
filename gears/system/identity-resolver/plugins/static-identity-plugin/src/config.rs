//! Configuration of the static identity plugin.

use std::fmt;

use identity_resolver_sdk::{TenantId, UserGroupId, UserId};
use serde::Deserialize;
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use uuid::Uuid;

/// Configuration of the plugin. It has no `Debug` form, because it has names in it.
///
/// An error of `serde` quotes the value that it cannot read, and here that can be a
/// name. So the error of this type says only where the value is. The one of
/// [`StaticIdentityPluginInstanceProbe`] still quotes a wrong vendor or priority.
#[derive(Clone, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct StaticIdentityPluginConfig {
    /// Vendor of the published plugin instance. The resolver selects by it.
    #[serde(default = "default_vendor")]
    pub vendor: String,

    /// Priority of the published plugin instance: the lowest value wins.
    #[serde(default = "default_priority")]
    pub priority: i16,

    /// All users of the deployment. Required, also when there are none: a plugin
    /// that somebody forgot to configure must not say that a user is not there.
    pub users: Vec<UserConfig>,

    /// All groups of the deployment. Required too: the plugin must not say either that
    /// nobody has a group.
    pub groups: Vec<GroupConfig>,

    /// Who may ask whether a user belongs to the own tenant. Without this setting
    /// nobody may.
    #[serde(default)]
    pub verifiers: Vec<VerifierConfig>,
}

impl<'de> Deserialize<'de> for StaticIdentityPluginConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut track = serde_path_to_error::Track::new();
        let tracked = serde_path_to_error::Deserializer::new(deserializer, &mut track);
        // The derived function, and not this one: it has the name of the type.
        Self::deserialize(tracked).map_err(|err| {
            let text = err.to_string();
            let place = match track.path().to_string() {
                root if root == "." => "the configuration".to_owned(),
                place => place,
            };
            // This text has the name of a field of ours and no value.
            if text.starts_with("missing field ") {
                de::Error::custom(format_args!("{place}: {text}"))
            } else {
                de::Error::custom(format_args!(
                    "{place} has an unknown key or a wrong value, which is not shown here"
                ))
            }
        })
    }
}

/// From which viewers of the tenant a user or a group is hidden: `everyone`, or a list
/// of subjects.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum HiddenFrom {
    /// Every viewer of the tenant sees it.
    #[default]
    Nobody,
    /// No viewer sees it.
    Everyone,
    /// These subjects do not see it, and the others do.
    Subjects(Vec<Uuid>),
}

impl<'de> Deserialize<'de> for HiddenFrom {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Form;

        impl<'de> Visitor<'de> for Form {
            type Value = HiddenFrom;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("`everyone` or a list of subjects")
            }

            fn visit_str<E: de::Error>(self, word: &str) -> Result<HiddenFrom, E> {
                if word == "everyone" {
                    return Ok(HiddenFrom::Everyone);
                }
                Err(E::invalid_value(de::Unexpected::Str(word), &self))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<HiddenFrom, A::Error> {
                let mut subjects = Vec::new();
                while let Some(subject) = seq.next_element()? {
                    subjects.push(subject);
                }
                Ok(HiddenFrom::Subjects(subjects))
            }
        }

        deserializer.deserialize_any(Form)
    }
}

/// One user.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserConfig {
    /// The home tenant of the user.
    pub tenant_id: TenantId,

    /// The id of the user. The same id in another tenant is another user.
    pub id: UserId,

    /// The name that the user signs in with.
    #[serde(default)]
    pub username: Option<String>,

    /// The first name.
    #[serde(default)]
    pub first_name: Option<String>,

    /// The last name.
    #[serde(default)]
    pub last_name: Option<String>,

    /// The name to show.
    #[serde(default)]
    pub display_name: Option<String>,

    /// The e-mail address.
    #[serde(default)]
    pub email: Option<String>,

    /// Which viewers of the tenant do not see this user. By default all of them do.
    #[serde(default)]
    pub hidden_from: HiddenFrom,
}

/// Somebody who may use `is_user_in_tenant`, for users of the own tenant.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifierConfig {
    /// The home tenant of the subject.
    pub tenant_id: TenantId,

    /// The subject: a user or a service.
    pub subject_id: Uuid,
}

/// The state of a configured group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupState {
    /// The group exists.
    #[default]
    Active,
    /// Its deletion has begun. Its members are still members.
    Deleting,
}

/// One group.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupConfig {
    /// The tenant that owns the group. Its members are users of this tenant.
    pub tenant_id: TenantId,

    /// The id of the group. No other group has it, in no tenant.
    pub id: UserGroupId,

    /// The name of the group.
    pub name: String,

    /// Which viewers of the tenant do not see this group. By default all of them do. The
    /// complete facts have it like any other group.
    #[serde(default)]
    pub hidden_from: HiddenFrom,

    /// The direct members, each one once. Each is one of the users.
    pub members: Vec<UserId>,

    /// The state of the group, `active` by default.
    #[serde(default)]
    pub state: GroupState,

    /// Whether the group has the mark for roles. Here the mark is this setting and nothing
    /// more: the plugin checks nothing because of it.
    pub role_assignable: bool,
}

fn default_vendor() -> String {
    "constructorfabric".to_owned()
}

const fn default_priority() -> i16 {
    100
}

/// What the published plugin instance needs of the configuration, with the same
/// defaults. A process that only publishes needs no users and groups.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct StaticIdentityPluginInstanceProbe {
    /// As [`StaticIdentityPluginConfig::vendor`].
    pub vendor: String,
    /// As [`StaticIdentityPluginConfig::priority`].
    pub priority: i16,
}

impl Default for StaticIdentityPluginInstanceProbe {
    fn default() -> Self {
        Self {
            vendor: default_vendor(),
            priority: default_priority(),
        }
    }
}
