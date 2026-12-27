//! A borrowed Instruments channel for clients that split sending a request
//! from consuming its reply. A subscription can also receive global pushes.
use super::{AuxValue, Client, Frame, Result, Session, bad};
pub(crate) struct Server {
    client: Client,
    waiting: Option<u32>,
}
pub(crate) struct Service<'a> {
    pub(crate) server: &'a mut Server,
    pub(crate) channel: i32,
}
pub(crate) async fn instruments(session: &mut Session) -> Result<Server> {
    Ok(Server {
        client: Client::connect(session).await?,
        waiting: None,
    })
}
impl Server {
    #[cfg(test)]
    pub(crate) fn new(stream: impl idevice::ReadWrite + 'static) -> Self {
        Self {
            client: Client::new(Box::new(stream), std::time::Duration::from_secs(2)),
            waiting: None,
        }
    }
    #[cfg(test)]
    pub(crate) async fn frame(&mut self) -> Result<Frame> {
        self.client.peer.read().await
    }
    pub(crate) async fn make_channel(&mut self, name: &str) -> Result<Service<'_>> {
        self.client.open(name).await?;
        let channel = self.client.channel;
        Ok(Service {
            server: self,
            channel,
        })
    }
}
impl Service<'_> {
    pub(crate) async fn call_method(
        &mut self,
        method: Option<&str>,
        args: Option<Vec<AuxValue>>,
        reply: bool,
    ) -> Result<()> {
        let client = &mut self.server.client;
        client.select(self.channel);
        client
            .write(method.ok_or_else(bad)?, args.unwrap_or_default(), reply)
            .await?;
        self.server.waiting = reply.then_some(client.peer.id);
        Ok(())
    }
    pub(crate) async fn read_message(&mut self) -> Result<Frame> {
        let client = &mut self.server.client;
        client.select(self.channel);
        let Some(id) = self.server.waiting.take() else {
            return client.notification().await?.frame();
        };
        client
            .peer
            .matching(|e| e.reply && e.channel == self.channel && e.id == id)
            .await?
            .frame()
    }
}
