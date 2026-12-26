use super::*;
use crate::domain::models::PeerId;

fn peer(seed: u8) -> PeerId {
    PeerId::from_public_key(&[seed; 32]).unwrap()
}

fn link() -> LinkId {
    LinkId::from_bytes([7; 16])
}

fn proof() -> HolderProof {
    HolderProof::from_bytes([3; 32])
}

fn frame(op: ShareOp) -> ShareFrame {
    ShareFrame { to: peer(1), op }
}

fn every_op() -> Vec<ShareOp> {
    let cursor = Cursor {
        snapshot: 4,
        seq: 9,
    };
    vec![
        ShareOp::Claim(ClaimBody {
            link: link(),
            secret: LinkSecret::from_bytes([5; 32]),
            proof: proof(),
        }),
        ShareOp::Resume(ResumeBody {
            link: link(),
            proof: proof(),
            generation: 2,
            cursor,
        }),
        ShareOp::Pull(PullBody {
            link: link(),
            proof: proof(),
            generation: 2,
            cursor,
        }),
        ShareOp::Chunk(ChunkBody {
            link: link(),
            snapshot: 4,
            index: 0,
            last: true,
            data: ChunkData::new(vec![1, 2, 3]).unwrap(),
        }),
        ShareOp::Delta(DeltaBody {
            link: link(),
            snapshot: 4,
            seq: 10,
            data: ChunkData::new(vec![9; 10]).unwrap(),
        }),
        ShareOp::Turn(TurnBody {
            link: link(),
            generation: Some(7),
        }),
        ShareOp::Turn(TurnBody {
            link: link(),
            generation: None,
        }),
        ShareOp::Counts(CountsBody {
            link: link(),
            ordinary: 1,
            elevated: 2,
            consent: 3,
        }),
        ShareOp::Offer(OfferBody {
            link: link(),
            request: "r1".into(),
            offer: "o1".into(),
            kind: OfferKind::Question,
            text: PrivateText::new("Which?"),
            choices: vec![
                OfferChoice {
                    id: "a".into(),
                    label: "A".into(),
                },
                OfferChoice {
                    id: "b".into(),
                    label: "B".into(),
                },
            ],
        }),
        ShareOp::Decide(DecideBody {
            link: link(),
            proof: proof(),
            generation: 2,
            request: "r1".into(),
            offer: "o1".into(),
            decision: Decision::Choose("a".into()),
        }),
        ShareOp::Stop(StopBody {
            link: link(),
            proof: proof(),
            generation: 2,
            turn: 7,
        }),
        ShareOp::Revoke(RevokeBody {
            link: link(),
            proof: proof(),
            generation: 2,
        }),
        ShareOp::End(EndBody {
            link: link(),
            why: EndReason::SessionEnded,
        }),
    ]
}

#[test]
fn every_operation_round_trips_and_the_body_stays_within_its_bound() {
    for op in every_op() {
        let text = encode_share(&frame(op.clone())).unwrap();
        assert!(text.len() <= MAX_SHARE_BODY_BYTES);
        let decoded = decode_share(&text).unwrap();
        assert_eq!(decoded, frame(op));
    }
}

#[test]
fn a_full_chunk_fits_the_body_bound() {
    let op = ShareOp::Chunk(ChunkBody {
        link: link(),
        snapshot: u64::MAX,
        index: u32::MAX,
        last: false,
        data: ChunkData::new(vec![0xAB; MAX_CHUNK_BYTES]).unwrap(),
    });
    let text = encode_share(&frame(op.clone())).unwrap();
    assert_eq!(decode_share(&text).unwrap().op, op);
    assert_eq!(
        ChunkData::new(vec![0; MAX_CHUNK_BYTES + 1]).unwrap_err(),
        ShareError::OutOfBounds
    );
}

#[test]
fn a_repeated_field_is_refused_where_it_is_read() {
    let text = encode_share(&frame(ShareOp::Revoke(RevokeBody {
        link: link(),
        proof: proof(),
        generation: 2,
    })))
    .unwrap();
    let doubled = text.replacen("\"generation\":2", "\"generation\":2,\"generation\":3", 1);
    assert_ne!(doubled, text);
    assert_eq!(decode_share(&doubled), Err(ShareError::DuplicateField));
    let outer = text.replacen("\"v\":1", "\"v\":1,\"v\":1", 1);
    assert_eq!(decode_share(&outer), Err(ShareError::DuplicateField));
}

#[test]
fn unknown_operations_unknown_fields_and_other_versions_are_refused() {
    let to = peer(1);
    let base = format!(
        "{{\"op\":{{\"end\":{{\"link\":\"{}\",\"why\":\"linkRevoked\"}}}},\"to\":\"{to}\",\"v\":1}}",
        link()
    );
    assert!(decode_share(&base).is_ok());
    assert_eq!(
        decode_share(&base.replace("\"end\"", "\"wipe\"")),
        Err(ShareError::Malformed)
    );
    assert_eq!(
        decode_share(&base.replace("\"why\"", "\"extra\":1,\"why\"")),
        Err(ShareError::Malformed)
    );
    assert_eq!(
        decode_share(&base.replace("\"v\":1", "\"v\":2")),
        Err(ShareError::UnsupportedVersion)
    );
    assert_eq!(
        decode_share(&"x".repeat(MAX_SHARE_BODY_BYTES + 1)),
        Err(ShareError::TooLarge)
    );
}

#[test]
fn offers_and_decisions_hold_to_their_bounds() {
    let offer = |kind, choices: Vec<OfferChoice>, text: &str| {
        encode_share(&frame(ShareOp::Offer(OfferBody {
            link: link(),
            request: "r".into(),
            offer: "o".into(),
            kind,
            text: PrivateText::new(text),
            choices,
        })))
    };
    let choice = |id: &str| OfferChoice {
        id: id.into(),
        label: id.into(),
    };
    assert!(offer(OfferKind::Tool, vec![], "ls").is_ok());
    assert!(offer(OfferKind::Tool, vec![choice("a"), choice("b")], "ls").is_err());
    assert!(offer(OfferKind::Question, vec![choice("a")], "?").is_err());
    assert!(offer(OfferKind::Question, vec![choice("a"), choice("a")], "?").is_err());
    let nine: Vec<_> = (0..9).map(|n| choice(&format!("c{n}"))).collect();
    assert!(offer(OfferKind::Question, nine, "?").is_err());
    assert!(offer(OfferKind::Tool, vec![], "").is_err());
    assert!(offer(OfferKind::Tool, vec![], "bad \u{1b}[2J").is_err());
    assert!(offer(OfferKind::Tool, vec![], "two\nlines").is_ok());
}

#[test]
fn the_decision_set_has_no_always_allow_to_send() {
    for text in ["\"allowOnce\"", "\"deny\"", "{\"choose\":\"a\"}"] {
        assert!(serde_json::from_str::<Decision>(text).is_ok(), "{text}");
    }
    for text in ["\"allowAlways\"", "\"always\"", "\"allow\""] {
        assert!(serde_json::from_str::<Decision>(text).is_err(), "{text}");
    }
}

#[test]
fn reply_tokens_round_trip_and_stay_short() {
    let granted = [Role::View, Role::Control].into_iter().flat_map(|role| {
        [false, true].into_iter().flat_map(move |dialogs| {
            [0, 1, 4096, u64::MAX].into_iter().map(move |generation| {
                ShareReply::Granted(GrantFacts {
                    role,
                    dialogs,
                    generation,
                })
            })
        })
    });
    for reply in [ShareReply::Accepted]
        .into_iter()
        .chain(granted)
        .chain(ShareRefusal::ALL.into_iter().map(ShareReply::Refused))
    {
        let token = reply.token();
        assert!(token.len() <= crate::domain::models::MAX_FRAME_ANSWER_BYTES);
        assert_eq!(ShareReply::parse(&token), Some(reply));
    }
    assert_eq!(ShareReply::parse("refused:because"), None);
    assert_eq!(ShareReply::parse(&"o".repeat(2048)), None);
}

#[test]
fn a_grant_token_names_the_role_the_option_and_the_generation_and_nothing_else_parses() {
    assert_eq!(
        ShareReply::Granted(GrantFacts {
            role: Role::Control,
            dialogs: true,
            generation: 12
        })
        .token(),
        "granted:control:d:12"
    );
    for bad in [
        "granted:",
        "granted:view",
        "granted:view:-",
        "granted:view:-:",
        "granted:view:-:01",
        "granted:view:-:+1",
        "granted:view:-:1:2",
        "granted:view:x:1",
        "granted:admin:-:1",
        "granted:View:-:1",
        "granted:view:-:18446744073709551616",
        "Granted:view:-:1",
    ] {
        assert_eq!(ShareReply::parse(bad), None, "{bad}");
    }
}

#[test]
fn a_link_round_trips_and_nothing_prints_its_secret() {
    let secret = LinkSecret::from_bytes([0xCD; 32]);
    let link = ShareLink::new(peer(2), LinkId::from_bytes([1; 16]), secret.clone());
    let text = link.encode();
    assert!(text.starts_with("rustain://watch/v1."));
    assert_eq!(ShareLink::parse(&text).unwrap(), link);
    assert_eq!(ShareLink::parse(&format!("  {text}\n")).unwrap(), link);
    let secret_text = text.rsplit('.').next().unwrap().to_owned();
    for shown in [
        format!("{link:?}"),
        format!("{secret:?}"),
        format!("{:?}", proof()),
        format!("{:?}", LinkText::new(&link)),
    ] {
        assert!(!shown.contains(&secret_text), "{shown}");
    }
    assert_eq!(LinkText::new(&link).parse().unwrap(), link);
}

#[test]
fn a_damaged_link_is_refused_with_its_own_reason() {
    let link = ShareLink::new(
        peer(2),
        LinkId::from_bytes([1; 16]),
        LinkSecret::from_bytes([2; 32]),
    );
    let text = link.encode();
    assert_eq!(
        ShareLink::parse(&text.replace("rustain://watch/v1.", "rustain://room/v1.")),
        Err(LinkError::Scheme)
    );
    assert_eq!(
        ShareLink::parse(&format!("{text}.extra")),
        Err(LinkError::Shape)
    );
    assert_eq!(
        ShareLink::parse(&text.replacen(peer(2).as_str(), "nothex", 1)),
        Err(LinkError::Origin)
    );
    let cut = &text[..text.len() - 1];
    assert_eq!(ShareLink::parse(cut), Err(LinkError::Damaged));
    assert_eq!(ShareLink::parse(&"a".repeat(600)), Err(LinkError::Shape));
}

#[test]
fn view_and_control_are_the_active_roles_and_dialogs_need_control() {
    assert!(ACTIVE_ROLES.contains(Role::View));
    assert!(ACTIVE_ROLES.contains(Role::Control), "control is S3's");
    assert!(GrantOptions::for_role(Role::Control, true).unwrap().dialogs);
    assert_eq!(
        GrantOptions::for_role(Role::View, true),
        Err(GrantError::DialogsNeedControl)
    );
    let both = RoleSet::EMPTY.with(Role::View).with(Role::Control);
    assert!(both.contains(Role::View) && both.contains(Role::Control));
}
