use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use schema::ir::Name;
use schema::workflow::{ByRole, RoleId, Workflow};

/// A workflow with a provider and class assigned to every role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    pub(crate) workflow: Workflow,
    pub(crate) placements: ByRole<Placement>,
}

impl Placed {
    pub fn workflow(&self) -> &Workflow {
        &self.workflow
    }

    /// Reuses assignments after an image build if placement requirements and phase capacity match.
    pub fn with_built_workflow(mut self, built: Workflow) -> Result<Self, String> {
        let previous = &self.workflow;
        let unchanged = previous
            .roles()
            .zip(built.roles())
            .all(|((role, before), (_, after))| {
                before.name == after.name
                    && before.user == after.user
                    && before.needs == after.needs
                    && previous.companions(role) == built.companions(role)
                    && before
                        .assets
                        .iter()
                        .map(|a| &a.path)
                        .eq(after.assets.iter().map(|a| &a.path))
            });
        if !unchanged
            || previous.ir().roles.len() != built.ir().roles.len()
            || previous.capacity().phases() != built.capacity().phases()
        {
            return Err("the built workflow changed the roles' placement requirements".to_owned());
        }
        self.workflow = built;
        Ok(self)
    }

    pub fn placement(&self, role: RoleId) -> &Placement {
        self.placements.get(role)
    }

    /// The chosen class's startup time limit.
    pub fn startup(&self, role: RoleId) -> Duration {
        self.placement(role).startup
    }

    /// Calls `f` once per used provider in name order, stopping at the first error.
    pub fn by_provider<T, E>(
        &self,
        mut f: impl FnMut(&Name) -> Result<T, E>,
    ) -> Result<ByProvider<T>, E> {
        let placements = self.placements.values();
        let providers: BTreeSet<&Name> = placements.map(|placement| &placement.provider).collect();
        let made = (providers.into_iter()).map(|provider| Ok((provider.clone(), f(provider)?)));
        Ok(ByProvider(made.collect::<Result<_, _>>()?))
    }
}

/// The provider and class chosen for a role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    pub provider: Name,
    pub class: Name,
    pub startup: Duration,
}

/// One value per provider used by a [`Placed`] workflow.
#[derive(Debug)]
pub struct ByProvider<T>(pub(crate) BTreeMap<Name, T>);

impl<T> ByProvider<T> {
    /// Panics if the workflow has no role on this provider.
    pub fn get(&self, provider: &Name) -> &T {
        &self.0[provider]
    }

    /// Iterates in provider name order.
    pub fn iter(&self) -> impl Iterator<Item = (&Name, &T)> {
        self.0.iter()
    }

    pub fn map<U>(self, mut f: impl FnMut(T) -> U) -> ByProvider<U> {
        let mapped = self.0.into_iter().map(|(name, value)| (name, f(value)));
        ByProvider(mapped.collect())
    }

    /// Maps the selected providers in name order, stopping at the first error.
    pub fn try_map<U, E>(
        self,
        mut f: impl FnMut(&Name, T) -> Result<U, E>,
    ) -> Result<ByProvider<U>, E> {
        let mapped = self.0.into_iter().map(|(name, value)| {
            let next = f(&name, value)?;
            Ok((name, next))
        });
        mapped.collect::<Result<_, _>>().map(ByProvider)
    }

    pub fn as_ref(&self) -> ByProvider<&T> {
        let borrowed = self.0.iter().map(|(name, value)| (name.clone(), value));
        ByProvider(borrowed.collect())
    }
}

impl<A, B> ByProvider<(A, B)> {
    /// Splits a map of pairs into two maps with the same provider keys.
    pub fn unzip(self) -> (ByProvider<A>, ByProvider<B>) {
        let (mut left, mut right) = (BTreeMap::new(), BTreeMap::new());
        for (name, (a, b)) in self.0 {
            left.insert(name.clone(), a);
            right.insert(name, b);
        }
        (ByProvider(left), ByProvider(right))
    }
}

impl<T> IntoIterator for ByProvider<T> {
    type Item = (Name, T);
    type IntoIter = std::collections::btree_map::IntoIter<Name, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}
