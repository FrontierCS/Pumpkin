use std::collections::BTreeMap;

use placement::Placed;
use provider::{CompanionDial, ImageRef, ListenDials};
use schema::ir::{Companion, CompanionName, Image, Name};
use schema::sandbox::{Endpoint, Listening, Relayed};
use schema::workflow::{CompanionId, RunnerId};

pub(crate) type WithCompanions<'p> = Vec<((CompanionId, &'p Companion), ImageRef)>;

pub(crate) struct Registrations<T> {
    pub(crate) main: T,
    pub(crate) companions: Vec<(CompanionId, CompanionName, T)>,
}

pub(crate) fn listening<T>(
    placed: &Placed,
    peer: impl Fn(&Name) -> Option<T>,
) -> Result<BTreeMap<RunnerId, T>, String> {
    let workflow = placed.workflow();
    let mut listening = BTreeMap::new();
    for (_, session) in workflow.sessions() {
        let runner = session.runner;
        if workflow.runner(runner).companions().len() == 0 {
            continue;
        }
        let assignment = placed.placement(runner.role());
        let on = &assignment.provider;
        let Some(listens) = peer(on) else {
            let class = &assignment.class;
            return Err(format!(
                "provider `{on}`'s class `{class}` offers companions without a companion image publisher"
            ));
        };
        listening.insert(runner, listens);
    }
    Ok(listening)
}

pub(crate) fn publish<'p, T, E: From<String>>(
    placed: &'p Placed,
    listening: &BTreeMap<RunnerId, T>,
    mut publish: impl FnMut(&T, &Name, &Name, &[Image]) -> Result<Vec<ImageRef>, E>,
) -> Result<BTreeMap<RunnerId, WithCompanions<'p>>, E> {
    let workflow = placed.workflow();
    let mut published = BTreeMap::new();
    for (&runner, peer) in listening {
        let declared: Vec<_> = workflow.runner(runner).companions().collect();
        let role = &workflow.sandbox(runner.role()).name;
        let on = &placed.placement(runner.role()).provider;
        let images: Vec<Image> = (declared.iter())
            .map(|(_, companion)| companion.image.clone())
            .collect();
        let references = publish(peer, on, role, &images)?;
        if references.len() != declared.len() {
            let miscounted = format!(
                "provider `{on}` published {} images for role `{role}`'s {} companions: expected \
                 one for each",
                references.len(),
                declared.len()
            );
            return Err(miscounted.into());
        }
        published.insert(runner, declared.into_iter().zip(references).collect());
    }
    Ok(published)
}

pub(crate) fn issue<T, E>(
    (main, waiting): (Listening, T),
    companions: Option<&WithCompanions<'_>>,
    mut relay: impl FnMut(&CompanionName) -> Result<(Relayed, T), E>,
) -> Result<(ListenDials, Registrations<T>), E> {
    let mut dials = ListenDials {
        main,
        companions: Vec::new(),
    };
    let mut registrations = Registrations {
        main: waiting,
        companions: Vec::new(),
    };
    for ((id, companion), image) in companions.into_iter().flatten() {
        let (relayed, waiting) = relay(&companion.name)?;
        dials.companions.push(CompanionDial {
            name: companion.name.clone(),
            image: image.clone(),
            user: companion.user,
            relayed,
        });
        registrations
            .companions
            .push((*id, companion.name.clone(), waiting));
    }
    Ok((dials, registrations))
}

impl<T> Registrations<T> {
    pub(crate) fn connect<U>(
        self,
        main: Endpoint,
        relay: Option<Endpoint>,
        begin: impl Fn(T, Endpoint) -> U,
    ) -> Result<Registrations<U>, String> {
        let companions = match relay {
            Some(_) if self.companions.is_empty() => {
                return Err(
                    "the provider returned a relay for a sandbox without companions".into(),
                );
            }
            Some(endpoint) => self
                .companions
                .into_iter()
                .map(|(id, name, waiting)| (id, name, begin(waiting, endpoint.clone())))
                .collect(),
            None if self.companions.is_empty() => Vec::new(),
            None => {
                return Err(format!(
                    "its create gave no relay, though it was given {} companions: expected the \
                 endpoint where its relay listens",
                    self.companions.len()
                ));
            }
        };
        Ok(Registrations {
            main: begin(self.main, main),
            companions,
        })
    }
}
