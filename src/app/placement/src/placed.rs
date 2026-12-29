use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use schema::ir::Name;
use schema::workflow::{ByRole, ParseErrors, RoleId, Workflow};

use super::{Candidate, Offer, select};

/// Chooses the eligible class with the least memory, then the least CPU.
/// Provider and class names break ties.
///
/// Returns the used providers or reports all unplaced roles in declaration order.
pub fn place<P>(
    workflow: Workflow,
    offered: BTreeMap<Name, P>,
    offer: impl Fn(&P) -> Offer<'_>,
) -> Result<(Placed, ByProvider<P>), ParseErrors> {
    let mut policies = Vec::new();
    let mut candidates = Vec::new();
    for (provider, offering) in &offered {
        let Offer { classes, policy } = offer(offering);
        policies.push((provider, policy));
        for (class, declared) in classes {
            candidates.push((
                Candidate {
                    provider,
                    class,
                    policy,
                },
                declared,
            ));
        }
    }
    candidates.sort_by_key(|(c, declared)| {
        (
            declared.offers.memory_bytes,
            declared.offers.cpu_millis,
            c.provider,
            c.class,
        )
    });
    let placements = workflow.check_roles(|(role, sandbox)| {
        let (c, declared) = select(
            sandbox,
            workflow.companions(role).len(),
            &candidates,
            &policies,
        )?;
        Ok(Placement {
            provider: c.provider.clone(),
            class: c.class.clone(),
            startup: Duration::from_secs(declared.startup_seconds.get()),
        })
    })?;
    let used: BTreeSet<_> = placements.values().map(|p| &p.provider).collect();
    let providers = offered
        .into_iter()
        .filter(|(name, _)| used.contains(name))
        .collect();
    Ok((
        Placed {
            workflow,
            placements,
        },
        ByProvider(providers),
    ))
}

/// A workflow with a provider and class assigned to every role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    workflow: Workflow,
    placements: ByRole<Placement>,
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
                    && previous.companions(role).len() == built.companions(role).len()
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
pub struct ByProvider<T>(BTreeMap<Name, T>);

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
