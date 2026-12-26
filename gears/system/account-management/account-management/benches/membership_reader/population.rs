//! Who is in which group: the test users, whose groups are the same in every
//! profile, and the numbers of everything around them.
//!
//! Every id follows from its number, so this program knows the right answers
//! without asking the database that it measures.

use uuid::Uuid;

/// The numbers of groups that the test users have. The last one is the default
/// of `user_groups.max_groups_per_user`.
pub const SIZES: [usize; 6] = [0, 3, 25, 26, 100, 200];

/// Everything but the number of links.
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    pub tenants: usize,
    /// The tenants that have groups, users and unrelated links. The test users
    /// are in the same tenants, so the links of their tenants grow too.
    pub busy_tenants: usize,
    pub groups_per_tenant: usize,
    pub users_per_tenant: usize,
    pub test_users_per_size: usize,
    /// One more tenant has this many groups, and each of its users is in all of
    /// them.
    pub ceiling: usize,
    pub users_at_the_ceiling: usize,
}

/// The deployment profile of AM: 100,000 tenants, 300,000 users and 30,000
/// groups.
pub const AM_PROFILE: Shape = Shape {
    tenants: 100_000,
    busy_tenants: 100,
    groups_per_tenant: 200,
    users_per_tenant: 3_000,
    test_users_per_size: 20,
    ceiling: 10_000,
    users_at_the_ceiling: 4,
};

/// A user with every group that the reader must return, in the order of the ids.
#[derive(Clone, Debug)]
pub struct TestUser {
    pub tenant: Uuid,
    pub id: Uuid,
    pub groups: Vec<Uuid>,
}

/// A row of `user_group_memberships`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link {
    pub tenant: Uuid,
    pub group: Uuid,
    pub user: Uuid,
}

/// Looks random, as the ids of a deployment do, and is always the same.
fn id(kind: &str, number: usize) -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, format!("{kind} {number}").as_bytes())
}

pub fn tenant_id(tenant: usize) -> Uuid {
    id("tenant", tenant)
}

fn group_id(tenant: usize, group: usize) -> Uuid {
    id(&format!("group of {tenant}"), group)
}

impl Shape {
    /// The tenant with [`Shape::ceiling`] groups.
    pub fn ceiling_tenant(&self) -> usize {
        self.busy_tenants
    }

    /// Every group, as the number of its tenant, its number there and its id.
    pub fn groups(&self) -> impl Iterator<Item = (usize, usize, Uuid)> {
        let of_tenant = move |tenant, groups| {
            (0..groups).map(move |group| (tenant, group, group_id(tenant, group)))
        };
        (0..self.busy_tenants)
            .flat_map(move |tenant| of_tenant(tenant, self.groups_per_tenant))
            .chain(of_tenant(self.ceiling_tenant(), self.ceiling))
    }

    /// The users of the unrelated links, as the number of their tenant, their
    /// number there and their id.
    pub fn users(&self) -> impl Iterator<Item = (usize, usize, Uuid)> {
        (0..self.busy_tenants * self.users_per_tenant).map(|user| {
            let tenant = user % self.busy_tenants;
            let number = user.div_euclid(self.busy_tenants);
            (tenant, number, id("user", user))
        })
    }

    /// The test users with one of [`SIZES`] groups. The sizes alternate.
    pub fn test_users(&self) -> Vec<TestUser> {
        let numbers = 0..self.test_users_per_size * SIZES.len();
        let user = |number: usize| {
            let tenant = number % self.busy_tenants;
            // Not the same groups for each user, so that a mix-up is noticed.
            let groups = (0..SIZES[number % SIZES.len()]).map(|step| {
                let group = (number + step) % self.groups_per_tenant;
                group_id(tenant, group)
            });
            TestUser::new(tenant_id(tenant), id("test user", number), groups)
        };
        numbers.map(user).collect()
    }

    /// The users with [`Shape::ceiling`] groups.
    pub fn ceiling_users(&self) -> Vec<TestUser> {
        let tenant = self.ceiling_tenant();
        let user = |number| {
            let groups = (0..self.ceiling).map(|group| group_id(tenant, group));
            TestUser::new(tenant_id(tenant), id("ceiling user", number), groups)
        };
        (0..self.users_at_the_ceiling).map(user).collect()
    }

    /// The links of all test users. Each one with one of [`SIZES`] groups also
    /// has two links in another tenant. No answer may contain them.
    pub fn test_links(&self) -> Vec<Link> {
        let users = self.test_users();
        let foreign = users.iter().enumerate().flat_map(|(number, user)| {
            let tenant = (number + 1) % self.busy_tenants;
            [0, 1].map(|group| Link {
                tenant: tenant_id(tenant),
                group: group_id(tenant, group),
                user: user.id,
            })
        });
        let ceiling = self.ceiling_users();
        let own = users.iter().chain(&ceiling).flat_map(|user| {
            user.groups.iter().map(|group| Link {
                tenant: user.tenant,
                group: *group,
                user: user.id,
            })
        });
        own.chain(foreign).collect()
    }
}

impl TestUser {
    fn new(tenant: Uuid, id: Uuid, groups: impl Iterator<Item = Uuid>) -> Self {
        let mut groups: Vec<_> = groups.collect();
        groups.sort_unstable();
        Self { tenant, id, groups }
    }
}
