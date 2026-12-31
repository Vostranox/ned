// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A session replay or a single file write can exceed the API's 16 MiB message limit.
//! Keep the API queue limits even for these larger messages.

use agent_client_protocol_schema::ProtocolVersion;
use ned_rpc::Limits;

pub const ACP_LIMITS: Limits = Limits {
    max_message: 64 << 20,
    ..Limits::API
};

pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::V1;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acp_messages_may_be_as_large_as_a_language_servers() {
        assert_eq!(ACP_LIMITS.max_message, Limits::LSP.max_message);
        assert_eq!(
            Limits {
                max_message: Limits::API.max_message,
                ..ACP_LIMITS
            },
            Limits::API,
            "only the message size differs from ned-api's"
        );
    }

    #[test]
    fn ned_speaks_version_one() {
        assert_eq!(PROTOCOL_VERSION.as_u16(), 1);
    }
}
