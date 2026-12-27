//! A borrowed Instruments channel for clients that split sending a request
//! from consuming its reply. A subscription can also receive global pushes.
use super::{AuxValue, Client, Frame, Result, Session, bad};
/// Refusals may carry private archived text. Never log the payload.
pub(crate) enum Reply {
    Accepted(Frame),
    Refused(Vec<u8>),
}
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
        if self.server.waiting.is_none() {
            self.server.client.select(self.channel);
            return self.server.client.notification().await?.frame();
        }
        match self.read_reply().await? {
            Reply::Accepted(f) => Ok(f),
            Reply::Refused(_) => Err(super::rejected()),
        }
    }
    pub(crate) async fn read_reply(&mut self) -> Result<Reply> {
        let id = self.server.waiting.take().ok_or_else(bad)?;
        let peer = &mut self.server.client.peer;
        let event = super::within(
            peer.timeout,
            peer.route(|e| e.reply && e.channel == self.channel && e.id == id),
        )
        .await?;
        if event.kind == 4 {
            let plist::Value::Data(bytes) = event.name else {
                return Err(bad());
            };
            return Ok(Reply::Refused(bytes));
        }
        event.frame().map(Reply::Accepted)
    }
}
