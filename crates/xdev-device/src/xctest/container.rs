//! House Arrest followed by the four AFC operations needed for one temporary file.
use super::dtx::{invalid, rejected};
use crate::debugger::{Socket, dict, disconnected, exchange};
use crate::error::Result;
use idevice::afc::{MAGIC, opcode::AfcOpcode, packet::AfcPacketHeader};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(super) struct Container {
    socket: Socket,
    sequence: u64,
}
impl Container {
    pub async fn vend(mut socket: Socket, bundle: &str) -> Result<Self> {
        let reply = exchange(
            &mut *socket,
            &dict([
                ("Command", "VendContainer".into()),
                ("Identifier", bundle.into()),
            ]),
        )
        .await?;
        if reply.get("Status").and_then(plist::Value::as_string) != Some("Complete") {
            return Err(rejected());
        }
        Ok(Self {
            socket,
            sequence: 0,
        })
    }
    async fn op(&mut self, operation: AfcOpcode, fields: &[u8], data: &[u8]) -> Result<u64> {
        let header_payload_len = 40u64.checked_add(fields.len() as u64).ok_or_else(invalid)?;
        let entire_len = header_payload_len
            .checked_add(data.len() as u64)
            .ok_or_else(invalid)?;
        let packet = AfcPacketHeader {
            magic: MAGIC,
            entire_len,
            header_payload_len,
            packet_num: self.sequence,
            operation,
        };
        let io = &mut self.socket;
        io.write_all(&packet.serialize())
            .await
            .map_err(disconnected)?;
        io.write_all(fields).await.map_err(disconnected)?;
        io.write_all(data).await.map_err(disconnected)?;
        let mut reply = [0u64; 6];
        for v in &mut reply {
            *v = io.read_u64_le().await.map_err(disconnected)?;
        }
        let [magic, total, header, seq, opcode, value] = reply;
        if magic != MAGIC || total != 48 || header != 48 || seq != self.sequence {
            return Err(invalid());
        }
        self.sequence = self.sequence.checked_add(1).ok_or_else(invalid)?;
        match (operation, opcode, value) {
            (AfcOpcode::FileOpen, 14, fd) => Ok(fd),
            (_, 1, 0) if !matches!(operation, AfcOpcode::FileOpen) => Ok(0),
            _ => Err(rejected()),
        }
    }
    pub async fn write(&mut self, path: &str, data: &[u8]) -> Result<()> {
        let mut fields = 4u64.to_le_bytes().to_vec();
        fields.extend(format!("{path}\0").bytes());
        let fd = self
            .op(AfcOpcode::FileOpen, &fields, &[])
            .await?
            .to_le_bytes();
        for chunk in data.chunks(64 * 1024) {
            self.op(AfcOpcode::Write, &fd, chunk).await?;
        }
        self.op(AfcOpcode::FileClose, &fd, &[]).await?;
        Ok(())
    }
    pub async fn remove(&mut self, path: &str) -> Result<()> {
        self.op(AfcOpcode::RemovePath, format!("{path}\0").as_bytes(), &[])
            .await?;
        Ok(())
    }
}
