//! PIN-authorized lockdown pairing for devices which advertise this capability.
use super::{
    ConnectOptions, DeviceError, Dictionary, Result, Value, certificates, exchange, host_id,
    usbmuxd_address, within,
};
use crate::pairing::{
    identity,
    remote::refused,
    wire::{Fields, crypt, derive, random, tlv},
};
use idevice::{ReadWrite, remote_pairing::RpPairingFile};
use idevice_srp::{client::SrpClient, groups::G_3072};
use std::net::SocketAddr;
use zeroize::Zeroizing;

async fn step(stream: &mut dyn ReadWrite, state: u8, fields: &[(u8, &[u8])]) -> Result<Fields> {
    let mut payload = tlv(fields)?;
    payload.extend([6, 1, state]);
    let request = plist::plist!({"Request":"CUPairingCreate","Label":"xdev-device","Flags":u8::from(state==1),"ProtocolVersion":2,"Payload":Value::Data(payload)});
    let response = exchange(stream, &request).await?;
    if response.contains_key("Error") {
        return Err(refused());
    }
    let bytes = response
        .get("ExtendedResponse")
        .and_then(Value::as_dictionary)
        .and_then(|d| d.get("Payload"))
        .and_then(Value::as_data)
        .ok_or_else(refused)?;
    let reply = Fields::parse(bytes)?;
    reply.check(6, &[state.saturating_add(1)])?;
    Ok(reply)
}
async fn setup<F: Future<Output = Result<String>>>(
    stream: &mut dyn ReadWrite,
    buid: &str,
    pin: impl FnOnce() -> F,
) -> Result<Zeroizing<Vec<u8>>> {
    let first = step(stream, 1, &[(0, &[0])]).await?;
    let salt = first.get(2)?;
    let public = first.get(3)?;
    if salt.len() != 16 || !(1..=384).contains(&public.len()) {
        return Err(refused());
    }
    let code = Zeroizing::new(pin().await?);
    if !matches!(code.len(), 4 | 6) || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err(DeviceError::invalid(
            "Enter the four or six digits on the device.",
        ));
    }
    let client = SrpClient::<sha2::Sha512>::new(&G_3072);
    let private = Zeroizing::new(random::<32>()?);
    let proof = client
        .process_reply(
            &*private,
            b"Pair-Setup",
            code.as_bytes(),
            salt,
            public,
            false,
        )
        .map_err(|_| refused())?;
    let public = client.compute_public_ephemeral(&*private);
    let answer = step(stream, 3, &[(3, &public), (4, proof.proof())]).await?;
    proof.verify_server(answer.get(4)?).map_err(|_| refused())?;
    let secret = proof.key();
    let key = derive(
        secret,
        b"Pair-Setup-Encrypt-Salt",
        b"Pair-Setup-Encrypt-Info",
    )?;
    let mut file = RpPairingFile::generate("xdev-device");
    file.identifier = buid.to_owned();
    let mut host = identity::local(secret, false, &file, random()?)?;
    host.extend(tlv(&[(18, &identity::permissions()?)])?);
    let data = crypt(&key, b"\0\0\0\0PS-Msg05", &host, true)?;
    let response = step(stream, 5, &[(5, &data)]).await?;
    let identity = crypt(&key, b"\0\0\0\0PS-Msg06", response.get(5)?, false)?;
    identity::signed_peer(secret, true, &Fields::parse(&identity)?)?;
    Ok(Zeroizing::new(secret.to_vec()))
}

async fn request(
    stream: &mut dyn ReadWrite,
    secret: &[u8],
    name: &str,
    body: &Value,
) -> Result<Dictionary> {
    let write = derive(secret, b"WriteKeySaltMDLD", b"WriteKeyInfoMDLD")?;
    let read = derive(secret, b"ReadKeySaltMDLD", b"ReadKeyInfoMDLD")?;
    let mut plain = Vec::new();
    body.to_writer_binary(&mut plain).map_err(|_| refused())?;
    let nonce = random::<12>()?;
    let data = crypt(&write, &nonce, &plain, true)?;
    let frame = plist::plist!({"Request":name,"Label":"xdev-device","ProtocolVersion":2,"Nonce":Value::Data(nonce.to_vec()),"Payload":Value::Data(data)});
    let response = exchange(stream, &frame).await?;
    if response.contains_key("Error") {
        return Err(refused());
    }
    let bytes = |k: &str| response.get(k).and_then(Value::as_data).ok_or_else(refused);
    let nonce = bytes("Nonce")?.first_chunk::<12>().ok_or_else(refused)?;
    let payload = crypt(&read, nonce, bytes("Payload")?, false)?;
    let reply: Dictionary = plist::from_bytes(&payload).map_err(|_| refused())?;
    if reply.contains_key("Error") {
        return Err(refused());
    }
    Ok(reply)
}

/// Pairs a device offering a lockdown PIN over Wi-Fi.
///
/// # Errors
/// Returns an error if the device refuses pairing or the record cannot be saved.
pub async fn pair_wireless<F: Future<Output = Result<String>>>(
    options: &ConnectOptions,
    address: SocketAddr,
    pin: impl FnOnce() -> F,
) -> Result<String> {
    if options.address.is_some() || options.rsd.is_some() || address.port() != 62078 {
        return Err(DeviceError::invalid(
            "Supply only the lockdown endpoint on port 62078.",
        ));
    }
    within(options.timeout, exchange_record(options, address, pin)).await
}

async fn exchange_record<F: Future<Output = Result<String>>>(
    options: &ConnectOptions,
    address: SocketAddr,
    pin: impl FnOnce() -> F,
) -> Result<String> {
    let mut daemon = usbmuxd_address(options).connect(0).await?;
    let buid = daemon.get_buid().await?;
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .map_err(super::lost)?;
    let secret = setup(&mut stream, &buid, pin).await?;
    let public = request(
        &mut stream,
        &secret,
        "GetValueCU",
        &plist::plist!({"Key":"DevicePublicKey"}),
    )
    .await?
    .remove("Value")
    .and_then(Value::into_data)
    .ok_or_else(refused)?;
    let wifi = request(
        &mut stream,
        &secret,
        "GetValueCU",
        &plist::plist!({"Key":"WiFiAddress"}),
    )
    .await?
    .remove("Value")
    .and_then(Value::into_string);
    let (mut record, key) = certificates::generate(public, host_id()?, buid).await?;
    let body = plist::plist!({"PairRecord":record.clone(),"PairingOptions":{"ExtendedPairingErrors":true}});
    let reply = request(&mut stream, &secret, "PairCU", &body).await?;
    let id = reply
        .get("UDID")
        .and_then(Value::as_string)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 80
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .ok_or_else(refused)?;
    if options
        .udid
        .as_deref()
        .is_some_and(|wanted| !crate::session::same_udid(wanted, id))
    {
        return Err(refused());
    }
    record.insert("HostPrivateKey".into(), Value::Data(key.clone()));
    record.insert("RootPrivateKey".into(), Value::Data(key));
    if let Some(wifi) = wifi {
        record.insert("WiFiMACAddress".into(), wifi.into());
    }
    if let Some(bag) = reply.get("EscrowBag").and_then(Value::as_data) {
        record.insert("EscrowBag".into(), Value::Data(bag.to_vec()));
    }
    let mut bytes = Vec::new();
    Value::Dictionary(record)
        .to_writer_xml(&mut bytes)
        .map_err(|_| refused())?;
    daemon.save_pair_record(id, bytes).await?;
    Ok(id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn rejects_wrong_state_and_bad_tag() {
        use crate::fake::{read_plist, write_plist};
        let (mut stream, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let server = async {
            let frame = read_plist(&mut peer).await.unwrap();
            assert_eq!(frame["Request"].as_string(), Some("CUPairingCreate"));
            assert_eq!(frame["Flags"].as_unsigned_integer(), Some(1));
            write_plist(
                &mut peer,
                &plist::plist!({"ExtendedResponse":{"Payload":Value::Data(vec![6,1,4])}}),
            )
            .await;
            let frame = read_plist(&mut peer).await.unwrap();
            assert_eq!(frame["Request"].as_string(), Some("PairCU"));
            assert!(frame.get("PairRecord").is_none());
            write_plist(
                &mut peer,
                &plist::plist!({"Nonce":Value::Data(vec![0;12]),"Payload":Value::Data(vec![0;16])}),
            )
            .await;
        };
        let client = async {
            assert!(step(&mut stream, 1, &[(0, &[0])]).await.is_err());
            assert!(
                request(
                    &mut stream,
                    b"test",
                    "PairCU",
                    &plist::plist!({"PairRecord":{}})
                )
                .await
                .is_err()
            );
        };
        tokio::join!(client, server);
    }
}
