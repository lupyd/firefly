---
title: Groups & Ratchet Trees
description: Managing MLS group states, epochs, channels, and membership changes.
---

# Groups & Ratchet Trees

In Message Layer Security (RFC 9420), groups are represented as binary cryptographic trees called **Ratchet Trees**.

---

## Group Lifecycle in Firefly

1. **Group Creation / Welcome**: When a user creates a group or adds a new member, an MLS `Welcome` package is created with the initial epoch state.
2. **Epoch Updates**: Whenever a member joins, leaves, or periodically rotates keys for Post-Compromise Security (PCS), an MLS `Commit` transitions the group to a new epoch.
3. **Local Persistence**: `firefly-client` automatically persists ratchet tree states, parent hashes, and secret ratchet keys in the local SQLite database.

---

## Channels Within Groups

Firefly supports multi-channel group architectures. Each group can have multiple channels sharing the group's underlying MLS ratchet tree:

- `groupId`: Uniquely identifies the MLS group ratchet context.
- `channelId`: Identifies the sub-topic or room within the group.

```typescript
// Sending to Channel #1 (General) in Group #100
await sendGroupMessage(client, 100, 1, "Hello General channel!");

// Sending to Channel #2 (Announcements) in Group #100
await sendGroupMessage(client, 100, 2, "Important announcement!");
```

Each channel in the group extension has a kind (`FireflyGroupChannel.type`): `1` text, `2` voice,
`3` workflow, with `0x10` added for a private channel. A workflow channel works like a text
channel; agents post their cards in it as messages with the `MESSAGE_TYPE_AGENT_CARD` bit (`8`).
The rules accept any kind, so treat one you don't know as text.

---

## Device Proofs

A member's device can prove to someone else in the group which member's device it is, without
sending any reusable token. It signs a payload with its MLS signature key for the group, and the
other side checks the signature against that member's leaf in its own copy of the roster.

```typescript
// payload must start with "gopala-monitor-v1\n" (DEVICE_PROOF_PREFIX); anything else is refused
const { credential, signature } = await client.signDeviceProof(groupId, payload);

// true only if `credential` is a leaf of `username` in the current roster (live credential)
// and the signature over `payload` verifies
const ok = await client.verifyDeviceProof(groupId, username, credential, payload, signature);
```

Rust: `FfiFireflyWsClient::sign_device_proof(group_id, payload)` and
`FfiFireflyWsClient::verify_device_proof(group_id, username, credential, payload, signature)`.
The fixed prefix keeps the key from being used to sign anything MLS would accept.

---

## Handling Group Events

When your client is added to a new group:

```typescript
client.client.onGroupJoined = async (groupId: number) => {
  console.log(`Joined new group: ${groupId}`);
  // Reload group ratchet caches
  await client.client.loadAllGroups();
};
```

---

## Next Steps

- **[Encrypted Messaging](./messaging/)**: Learn about group and 1-on-1 message payloads.
- **[Chatbot Framework](../bot/framework/)**: Handle group commands with contextual auto-replies.
- **[Web Embedding](../embedding/web-embedding/)**: Embed group chat rooms in web pages.
