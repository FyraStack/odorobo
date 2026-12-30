use kameo::prelude::*;
use stable_eyre::{Report, Result, eyre::eyre};

#[derive(RemoteActor)]
pub struct StorageActor;

impl Actor for StorageActor {
    type Args = ();
    type Error = Report;

    async fn on_start(_state: Self::Args, _actor_ref: ActorRef<Self>) -> Result<Self, Self::Error> {
        Err(eyre!("storage service is not implemented"))
    }
}
