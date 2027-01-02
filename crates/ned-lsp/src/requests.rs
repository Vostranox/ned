// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::any::{Any, TypeId};
use std::fmt;

use lsp_types::{
    ClientCapabilities, ClientInfo, CodeActionCapabilityResolveSupport, CodeActionClientCapabilities,
    CodeActionKindLiteralSupport, CodeActionLiteralSupport, CodeLensClientCapabilities,
    CodeLensWorkspaceClientCapabilities, CompletionClientCapabilities, CompletionItem,
    CompletionItemCapability, CompletionItemCapabilityResolveSupport, CompletionItemTag, CompletionList,
    CompletionResponse, DiagnosticClientCapabilities, DiagnosticTag, DidChangeWatchedFilesClientCapabilities,
    DocumentSymbolClientCapabilities, DynamicRegistrationClientCapabilities, FailureHandlingKind,
    GeneralClientCapabilities, GotoCapability, HoverClientCapabilities, InitializeParams,
    InlayHintClientCapabilities, InlayHintWorkspaceClientCapabilities, InsertTextMode, InsertTextModeSupport,
    MarkupKind, ParameterInformationSettings, PublishDiagnosticsClientCapabilities, RenameClientCapabilities,
    ResourceOperationKind, SemanticTokenModifier, SemanticTokenType, SemanticTokensClientCapabilities,
    SemanticTokensClientCapabilitiesRequests, SemanticTokensFullOptions,
    SemanticTokensWorkspaceClientCapabilities, ShowDocumentClientCapabilities,
    SignatureHelpClientCapabilities, SignatureInformationSettings, TagSupport,
    TextDocumentClientCapabilities, TextDocumentSyncClientCapabilities, TokenFormat,
    WindowClientCapabilities, WorkspaceClientCapabilities, WorkspaceEditClientCapabilities, WorkspaceFolder,
};
use serde::de::value::{MapAccessDeserializer, SeqAccessDeserializer};
use serde::de::{DeserializeOwned, Error as _, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use crate::encoding::PositionEncoding;
use crate::registry::ServerSpec;
use crate::uri::Uri;

#[expect(
    deprecated,
    reason = "servers that predate workspace folders read the root from rootUri, so it is still sent"
)]
pub fn initialize_params(spec: &ServerSpec, root: &Uri, folder_name: &str) -> InitializeParams {
    InitializeParams {
        process_id: Some(std::process::id()),
        root_uri: Some(root.to_lsp()),
        initialization_options: spec.initialization_options.clone(),
        capabilities: client_capabilities(spec),
        workspace_folders: Some(vec![WorkspaceFolder {
            uri: root.to_lsp(),
            name: folder_name.to_owned(),
        }]),
        client_info: Some(ClientInfo {
            name: "ned".to_owned(),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        }),
        ..InitializeParams::default()
    }
}

/// Add clangd's inactive regions capability by hand because lsp-types lacks the field.
pub fn initialize_message(
    spec: &ServerSpec,
    root: &Uri,
    folder_name: &str,
) -> Result<Value, serde_json::Error> {
    let mut params = serde_json::to_value(initialize_params(spec, root, folder_name))?;
    if let Some(text_document) = params
        .pointer_mut("/capabilities/textDocument")
        .and_then(Value::as_object_mut)
    {
        text_document.insert(
            "inactiveRegionsCapabilities".to_owned(),
            json!({ "inactiveRegions": true }),
        );
    }
    Ok(params)
}

/// Advertise hints, lenses and semantic tokens up front so they can be toggled live.
/// On-type formatting is omitted.
pub fn client_capabilities(spec: &ServerSpec) -> ClientCapabilities {
    let encodings = PositionEncoding::OFFERED.map(PositionEncoding::kind);
    ClientCapabilities {
        workspace: Some(workspace_capabilities()),
        text_document: Some(text_document_capabilities(spec.snippets)),
        window: Some(WindowClientCapabilities {
            work_done_progress: Some(true),
            show_document: Some(ShowDocumentClientCapabilities { support: true }),
            ..WindowClientCapabilities::default()
        }),
        general: Some(GeneralClientCapabilities {
            position_encodings: Some(encodings.to_vec()),
            ..GeneralClientCapabilities::default()
        }),
        experimental: Some(json!({
            "commands": { "commands": ["rust-analyzer.runSingle", "rust-analyzer.showReferences"] }
        })),
        ..ClientCapabilities::default()
    }
}

const NO_DYNAMIC_REGISTRATION: Option<DynamicRegistrationClientCapabilities> =
    Some(DynamicRegistrationClientCapabilities {
        dynamic_registration: Some(false),
    });

fn workspace_capabilities() -> WorkspaceClientCapabilities {
    WorkspaceClientCapabilities {
        apply_edit: Some(true),
        workspace_edit: Some(WorkspaceEditClientCapabilities {
            document_changes: Some(true),
            resource_operations: Some(vec![
                ResourceOperationKind::Create,
                ResourceOperationKind::Rename,
                ResourceOperationKind::Delete,
            ]),
            failure_handling: Some(FailureHandlingKind::Abort),
            ..WorkspaceEditClientCapabilities::default()
        }),
        did_change_configuration: NO_DYNAMIC_REGISTRATION,
        did_change_watched_files: Some(DidChangeWatchedFilesClientCapabilities {
            dynamic_registration: Some(false),
            relative_pattern_support: None,
        }),
        execute_command: NO_DYNAMIC_REGISTRATION,
        workspace_folders: Some(true),
        configuration: Some(true),
        inlay_hint: Some(InlayHintWorkspaceClientCapabilities {
            refresh_support: Some(true),
        }),
        code_lens: Some(CodeLensWorkspaceClientCapabilities {
            refresh_support: Some(true),
        }),
        semantic_tokens: Some(SemanticTokensWorkspaceClientCapabilities {
            refresh_support: Some(true),
        }),
        ..WorkspaceClientCapabilities::default()
    }
}

fn semantic_tokens() -> SemanticTokensClientCapabilities {
    use SemanticTokenModifier as M;
    use SemanticTokenType as T;
    SemanticTokensClientCapabilities {
        dynamic_registration: Some(false),
        requests: SemanticTokensClientCapabilitiesRequests {
            range: Some(true),
            full: Some(SemanticTokensFullOptions::Delta { delta: Some(true) }),
        },
        token_types: vec![
            T::NAMESPACE,
            T::TYPE,
            T::CLASS,
            T::ENUM,
            T::INTERFACE,
            T::STRUCT,
            T::TYPE_PARAMETER,
            T::PARAMETER,
            T::VARIABLE,
            T::PROPERTY,
            T::ENUM_MEMBER,
            T::EVENT,
            T::FUNCTION,
            T::METHOD,
            T::MACRO,
            T::KEYWORD,
            T::MODIFIER,
            T::COMMENT,
            T::STRING,
            T::NUMBER,
            T::REGEXP,
            T::OPERATOR,
            T::DECORATOR,
        ],
        token_modifiers: vec![
            M::DECLARATION,
            M::DEFINITION,
            M::READONLY,
            M::STATIC,
            M::DEPRECATED,
            M::ABSTRACT,
            M::ASYNC,
            M::MODIFICATION,
            M::DOCUMENTATION,
            M::DEFAULT_LIBRARY,
        ],
        formats: vec![TokenFormat::RELATIVE],
        overlapping_token_support: Some(false),
        multiline_token_support: Some(false),
        augments_syntax_tokens: Some(true),
        ..SemanticTokensClientCapabilities::default()
    }
}

fn text_document_capabilities(snippets: bool) -> TextDocumentClientCapabilities {
    let goto = || {
        Some(GotoCapability {
            dynamic_registration: Some(false),
            link_support: Some(true),
        })
    };
    let markup = || Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]);
    TextDocumentClientCapabilities {
        synchronization: Some(TextDocumentSyncClientCapabilities {
            dynamic_registration: Some(false),
            will_save: Some(false),
            will_save_wait_until: Some(false),
            did_save: Some(true),
        }),
        completion: Some(CompletionClientCapabilities {
            insert_text_mode: Some(InsertTextMode::ADJUST_INDENTATION),
            completion_item: Some(CompletionItemCapability {
                snippet_support: Some(snippets),
                insert_text_mode_support: Some(InsertTextModeSupport {
                    value_set: vec![InsertTextMode::AS_IS, InsertTextMode::ADJUST_INDENTATION],
                }),
                documentation_format: markup(),
                deprecated_support: Some(true),
                tag_support: Some(TagSupport {
                    value_set: vec![CompletionItemTag::DEPRECATED],
                }),
                insert_replace_support: Some(true),
                // Only accepted items are resolved, so popup documentation and detail must arrive up front.
                // rust-analyzer requires edit resolution for completions that add imports.
                resolve_support: Some(CompletionItemCapabilityResolveSupport {
                    properties: vec!["additionalTextEdits".to_owned()],
                }),
                label_details_support: Some(true),
                ..CompletionItemCapability::default()
            }),
            context_support: Some(true),
            ..CompletionClientCapabilities::default()
        }),
        hover: Some(HoverClientCapabilities {
            dynamic_registration: Some(false),
            content_format: markup(),
        }),
        signature_help: Some(SignatureHelpClientCapabilities {
            signature_information: Some(SignatureInformationSettings {
                documentation_format: markup(),
                parameter_information: Some(ParameterInformationSettings {
                    label_offset_support: Some(true),
                }),
                active_parameter_support: Some(true),
            }),
            ..SignatureHelpClientCapabilities::default()
        }),
        references: NO_DYNAMIC_REGISTRATION,
        document_highlight: NO_DYNAMIC_REGISTRATION,
        call_hierarchy: NO_DYNAMIC_REGISTRATION,
        type_hierarchy: NO_DYNAMIC_REGISTRATION,
        document_symbol: Some(DocumentSymbolClientCapabilities {
            hierarchical_document_symbol_support: Some(true),
            ..DocumentSymbolClientCapabilities::default()
        }),
        formatting: NO_DYNAMIC_REGISTRATION,
        range_formatting: NO_DYNAMIC_REGISTRATION,
        declaration: goto(),
        definition: goto(),
        type_definition: goto(),
        implementation: goto(),
        code_action: Some(CodeActionClientCapabilities {
            code_action_literal_support: Some(CodeActionLiteralSupport {
                code_action_kind: CodeActionKindLiteralSupport {
                    value_set: [
                        "quickfix",
                        "refactor",
                        "refactor.extract",
                        "refactor.inline",
                        "refactor.rewrite",
                        "source",
                        "source.organizeImports",
                    ]
                    .map(String::from)
                    .to_vec(),
                },
            }),
            is_preferred_support: Some(true),
            disabled_support: Some(true),
            data_support: Some(true),
            resolve_support: Some(CodeActionCapabilityResolveSupport {
                properties: vec!["edit".to_owned(), "command".to_owned()],
            }),
            ..CodeActionClientCapabilities::default()
        }),
        rename: Some(RenameClientCapabilities {
            prepare_support: Some(true),
            ..RenameClientCapabilities::default()
        }),
        inlay_hint: Some(InlayHintClientCapabilities {
            dynamic_registration: Some(false),
            // ned displays labels as received and never calls `inlayHint/resolve`.
            resolve_support: None,
        }),
        code_lens: Some(CodeLensClientCapabilities {
            dynamic_registration: Some(false),
        }),
        semantic_tokens: Some(semantic_tokens()),
        publish_diagnostics: Some(PublishDiagnosticsClientCapabilities {
            related_information: Some(true),
            tag_support: Some(TagSupport {
                value_set: vec![DiagnosticTag::UNNECESSARY, DiagnosticTag::DEPRECATED],
            }),
            version_support: Some(true),
            code_description_support: Some(true),
            data_support: Some(true),
        }),
        // Some servers offer `diagnosticProvider` only when the client announces pull diagnostics.
        // Push and pull share one set of diagnostics per buffer and server.
        diagnostic: Some(DiagnosticClientCapabilities {
            dynamic_registration: Some(false),
            related_document_support: Some(false),
        }),
        ..TextDocumentClientCapabilities::default()
    }
}

/// Decode completions by JSON shape to avoid buffering the entire result for an untagged enum.
pub struct Shaped<T>(pub T);

impl<'de, T: DeserializeOwned + 'static> Deserialize<'de> for Shaped<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if TypeId::of::<T>() != TypeId::of::<Option<CompletionResponse>>() {
            return T::deserialize(deserializer).map(Shaped);
        }
        let completion: Box<dyn Any> = Box::new(deserializer.deserialize_any(CompletionShape)?);
        completion
            .downcast::<T>()
            .map(|completion| Shaped(*completion))
            .map_err(|_| D::Error::custom("a completion result decoded as another type"))
    }
}

struct CompletionShape;

impl<'de> Visitor<'de> for CompletionShape {
    type Value = Option<CompletionResponse>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a completion list, completion items or null")
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        let list = CompletionList::deserialize(MapAccessDeserializer::new(map))?;
        Ok(Some(CompletionResponse::List(list)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        let items = Vec::<CompletionItem>::deserialize(SeqAccessDeserializer::new(seq))?;
        Ok(Some(CompletionResponse::Array(items)))
    }
}
