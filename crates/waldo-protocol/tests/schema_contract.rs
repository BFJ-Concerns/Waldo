use waldo_protocol::{
    ActRequest, Action, ClientMessage, ClipboardPreservationId, ClipboardRepresentation,
    LogicalPoint, LogicalSize, ObservationId, PointerButton, PublishedSchema, RequestId,
    ServerMessage, StopResult, WindowId, published_schema,
};

#[test]
fn action_documents_round_trip_through_the_shared_wire_types() {
    let message = ClientMessage::Act {
        request_id: RequestId::new(7),
        request: ActRequest::new(
            ObservationId::new(12),
            vec![Action::PointerClick {
                position: LogicalPoint { x: 120.5, y: 42.0 },
                button: PointerButton::Primary,
                count: 1,
            }],
        ),
    };

    let json = serde_json::to_string(&message).unwrap();
    let decoded: ClientMessage = serde_json::from_str(&json).unwrap();

    assert_eq!(decoded, message);
    assert!(json.contains(r#""type":"act""#));
    assert!(json.contains(r#""type":"pointer_click""#));
}

#[test]
fn atomic_clipboard_offer_is_additive_to_the_single_representation_action() {
    let old = Action::ClipboardWrite {
        mime_type: "text/plain".into(),
        data_base64: "cGxhaW4=".into(),
    };
    let offer = Action::ClipboardWriteOffer {
        representations: vec![
            ClipboardRepresentation {
                mime_type: "text/html".into(),
                data_base64: "PGI+aHRtbDwvYj4=".into(),
            },
            ClipboardRepresentation {
                mime_type: "text/plain".into(),
                data_base64: "cGxhaW4=".into(),
            },
        ],
    };

    for action in [old, offer] {
        let json = serde_json::to_string(&action).unwrap();
        assert_eq!(serde_json::from_str::<Action>(&json).unwrap(), action);
    }
}

#[test]
fn clipboard_keep_is_additive_to_the_preservation_actions() {
    let actions = [
        Action::ClipboardPreserve {},
        Action::ClipboardRestore {
            preservation_id: ClipboardPreservationId::new(7),
        },
        Action::ClipboardKeep {
            preservation_id: ClipboardPreservationId::new(7),
        },
    ];

    for action in actions {
        let json = serde_json::to_string(&action).unwrap();
        assert_eq!(serde_json::from_str::<Action>(&json).unwrap(), action);
    }
}

#[test]
fn unknown_action_variants_fail_closed() {
    let json = r#"
        {
          "type": "act",
          "request_id": 7,
          "request": {
            "observation_id": 12,
            "actions": [{"type": "launch_shell", "command": "nope"}],
            "verification": []
          }
        }
    "#;

    let error = serde_json::from_str::<ClientMessage>(json).unwrap_err();

    assert!(error.to_string().contains("unknown variant"));
}

#[test]
fn an_observation_names_a_window_to_read_only_where_it_is_asked_to() {
    let unnamed = r#"{"type":"observe","request_id":2,"request":{"source":{"type":"output","output_id":"DP-1"},"include_accessibility":true}}"#;
    let mut message: ClientMessage = serde_json::from_str(unnamed).unwrap();
    // A controller that does not know the field refuses it, so it is sent
    // only where a window is named.
    let sent = serde_json::to_value(&message).unwrap();
    assert_eq!(sent["request"].get("accessibility_window"), None);

    let ClientMessage::Observe { request, .. } = &mut message else {
        panic!("an Observe was decoded as another request");
    };
    request.accessibility_window = Some(WindowId("7".into()));
    let sent = serde_json::to_value(&message).unwrap();
    assert_eq!(sent["request"]["accessibility_window"], "7");
    assert_eq!(
        serde_json::from_value::<ClientMessage>(sent).unwrap(),
        message
    );
}

#[test]
fn unsupported_fields_inside_requests_are_refused() {
    // Each valid request, and the field added to it that it does not take.
    let cases = [
        // A selector mixing two sources' identities.
        (
            r#"{"type":"observe","request_id":2,"request":{"source":{"type":"output","output_id":"DP-1"},"include_accessibility":false}}"#,
            r#""output_id":"DP-1""#,
            r#""output_id":"DP-1","window_id":"7""#,
        ),
        // An action parameter.
        (
            r#"{"type":"act","request_id":3,"request":{"observation_id":1,"actions":[{"type":"key","key":"Return","state":"pressed"}],"verification":[]}}"#,
            r#""state":"pressed""#,
            r#""state":"pressed","repeat":3"#,
        ),
        // A predicate parameter.
        (
            r#"{"type":"act","request_id":4,"request":{"observation_id":1,"actions":[],"verification":[{"type":"process_exited","pid":4}]}}"#,
            r#""pid":4"#,
            r#""pid":4,"signal":9"#,
        ),
        // An envelope field outside the message's own.
        (
            r#"{"type":"stop","request_id":5,"request":{}}"#,
            r#""request":{}"#,
            r#""request":{},"force":true"#,
        ),
    ];
    for (valid, field, extended) in cases {
        serde_json::from_str::<ClientMessage>(valid)
            .unwrap_or_else(|error| panic!("{valid}: {error}"));
        let refused = valid.replacen(field, extended, 1);
        assert_ne!(refused, valid);
        assert!(
            serde_json::from_str::<ClientMessage>(&refused).is_err(),
            "accepted {refused}"
        );
    }
}

#[test]
fn fieldless_request_variants_reject_extra_fields_in_decoding_and_schema() {
    fn check<T: serde::de::DeserializeOwned + schemars::JsonSchema>(variant: &str) {
        let valid = serde_json::json!({ "type": variant });
        assert!(serde_json::from_value::<T>(valid).is_ok());
        let invalid = serde_json::json!({ "type": variant, "extra": 4 });
        assert!(serde_json::from_value::<T>(invalid).is_err());

        let schema = serde_json::to_value(schemars::schema_for!(T)).unwrap();
        let variant_schema = schema["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|schema| schema["properties"]["type"]["const"] == variant)
            .expect("schema includes the variant");
        assert_eq!(variant_schema["additionalProperties"], false);
    }

    use waldo_protocol::{
        AccessibilityOperation, DesktopSelector, WindowOperation, WorkspaceOperation,
    };

    check::<DesktopSelector>("live");
    check::<DesktopSelector>("private");
    check::<AccessibilityOperation>("focus");
    check::<AccessibilityOperation>("select");
    check::<WindowOperation>("focus");
    check::<WindowOperation>("close");
    check::<WorkspaceOperation>("focus");
    check::<Action>("clipboard_preserve");
}

#[test]
fn additive_result_fields_are_ignored_by_older_readers() {
    let json = r#"
        {
          "type": "stopped",
          "request_id": 8,
          "result": {"released_sessions": [], "future_field": true},
          "future_envelope_field": "also ignored"
        }
    "#;

    let decoded: ServerMessage = serde_json::from_str(json).unwrap();

    assert_eq!(
        decoded,
        ServerMessage::Stopped {
            request_id: RequestId::new(8),
            result: StopResult {
                released_sessions: Vec::new(),
                cleanup_limitation: None,
            },
        }
    );
}

#[test]
fn a_window_size_ignores_fields_its_reader_does_not_know() {
    let decoded: LogicalSize =
        serde_json::from_str(r#"{"width": 640.0, "height": 480.0, "future_field": 1}"#).unwrap();

    assert_eq!(
        decoded,
        LogicalSize {
            width: 640.0,
            height: 480.0,
        }
    );
    let schema = serde_json::to_value(schemars::schema_for!(LogicalSize)).unwrap();
    assert_ne!(schema["additionalProperties"], false);
}

/// The `type` of each message a published message schema allows, in order.
fn message_types(messages: &serde_json::Value) -> Vec<&str> {
    messages["oneOf"]
        .as_array()
        .expect("a message schema is a oneOf of its messages")
        .iter()
        .map(|message| {
            message["properties"]["type"]["const"]
                .as_str()
                .expect("every message names its type")
        })
        .collect()
}

#[test]
fn published_schema_names_every_top_level_operation() {
    let schema = published_schema();
    let encoded = serde_json::to_string(&schema).unwrap();

    assert_eq!(schema.schema_major, waldo_protocol::SCHEMA_MAJOR_VERSION);
    let value = serde_json::to_value(&schema).unwrap();
    assert_eq!(
        message_types(&value["client_messages"]),
        [
            "hello",
            "observe",
            "act",
            "query",
            "stop",
            "handover",
            "list_desktops",
            "start_desktop",
            "end_desktop",
            "prepare_launch",
        ]
    );
    assert_eq!(
        message_types(&value["server_messages"]),
        [
            "connected",
            "observed",
            "acted",
            "queried",
            "stopped",
            "handed_over",
            "desktops",
            "desktop_started",
            "desktop_ended",
            "launch_prepared",
            "error",
        ]
    );
    for removed in ["\"cursor\"", "CursorState"] {
        assert!(!encoded.contains(removed), "schema advertises {removed}");
    }
    let client = value["client_messages"].to_string();
    assert!(client.contains("Reserved for wire compatibility; unread by the controller"));
}

/// A program that depends on this crate reads what `waldo schema` prints.
#[test]
fn a_published_schema_is_read_back_as_it_was_written() {
    let schema = published_schema();
    let printed = serde_json::to_string_pretty(&schema).unwrap();
    assert_eq!(
        serde_json::from_str::<PublishedSchema>(&printed).unwrap(),
        schema
    );
}

#[test]
fn acted_schema_exposes_completion_evidence_under_the_result() {
    let server = serde_json::to_value(published_schema().server_messages).unwrap();
    let acted = server["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["properties"]["type"]["const"] == "acted")
        .expect("the schema publishes Acted");
    assert_eq!(acted["properties"]["result"]["$ref"], "#/$defs/ActResult");

    let act_result = &server["$defs"]["ActResult"];
    assert!(
        act_result["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|field| field == "completion_evidence"),
        "ActResult must require completion_evidence"
    );
    let result = &act_result["properties"];
    assert_eq!(
        result["application_outcome"]["$ref"],
        "#/$defs/ApplicationOutcome"
    );
    assert_eq!(
        result["completion_evidence"]["$ref"],
        "#/$defs/CompletionEvidence"
    );
    let evidence = &server["$defs"]["CompletionEvidence"];
    let properties = &evidence["properties"];
    assert_eq!(
        properties["frame_state"]["$ref"],
        "#/$defs/ApplicationFrameState"
    );
    assert_eq!(properties["settle_deadline_reached"]["type"], "boolean");
    assert_eq!(
        properties["verification_agreement"]["$ref"],
        "#/$defs/EvidenceAgreement"
    );
    assert_eq!(
        properties["frames_compared"]["type"],
        serde_json::json!(["integer", "null"])
    );
    assert_eq!(properties["frames_compared"]["minimum"], 0);
    assert!(
        !evidence["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "frames_compared")
    );

    let description = result["observation"]["description"].as_str().unwrap();
    assert!(description.contains("bounded sampling"), "{description}");
    assert!(description.contains("completion_evidence"), "{description}");
}
