use crate::Lifecycle;
use anyhow::Result;
use std::collections::HashMap;
use tokio::sync::mpsc::UnboundedSender;
use zbus::{Connection, Proxy, fdo::RequestNameFlags, zvariant::OwnedValue};

const NAME: &str = "io.hyperclix.App";
const PATH: &str = "/io/hyperclix/App";

struct Application(UnboundedSender<Lifecycle>);

#[zbus::interface(name = "org.freedesktop.Application")]
impl Application {
    fn activate(&self, _platform_data: HashMap<String, OwnedValue>) {
        let _ = self.0.send(Lifecycle::Open);
    }
}

pub struct Instance {
    pub(super) bus: Connection,
}

impl Instance {
    /// Export the object before taking the name so a concurrent launch can activate it.
    pub async fn acquire(tx: UnboundedSender<Lifecycle>) -> Result<Option<Self>> {
        let bus = Connection::session().await?;
        bus.object_server().at(PATH, Application(tx)).await?;
        match bus
            .request_name_with_flags(NAME, RequestNameFlags::DoNotQueue.into())
            .await
        {
            Ok(_) => Ok(Some(Self { bus })),
            Err(zbus::Error::NameTaken) => {
                let proxy = Proxy::new(&bus, NAME, PATH, "org.freedesktop.Application").await?;
                proxy
                    .call::<_, _, ()>("Activate", &(HashMap::<String, OwnedValue>::new(),))
                    .await?;
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }
}
