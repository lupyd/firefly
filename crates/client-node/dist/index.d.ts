export * as protos from './protos/message';
/** Group/channel permission bits. Existing values and wire masks are unchanged. */
export declare enum UserPermission {
    SeeMessage = 1,
    PinMessage = 2,
    AddMessage = 4,
    ManageChannel = 8,
    ManageRole = 16,
    ManageMember = 32,
    ManageGroup = 64,
    NullPermission = 128
}
export declare const DEFAULT_GROUP_PERMISSIONS: number;
/** `GroupMessageInner.message_type` bit of an agent card (firefly_protos::MESSAGE_TYPE_AGENT_CARD). */
export declare const MESSAGE_TYPE_AGENT_CARD: number;
/** Group channel kind of a workflow channel (firefly_core::config::CHANNEL_TYPE_WORKFLOW). */
export declare const CHANNEL_TYPE_WORKFLOW = 3;
/** Every device proof payload starts with exactly this. */
export declare const DEVICE_PROOF_PREFIX = "gopala-monitor-v1\n";
export interface DeviceProof {
    /** The signing device's leaf key in the group. */
    credential: Uint8Array;
    signature: Uint8Array;
}
export interface RawUserMessage {
    id: number;
    other: string;
    message: Uint8Array;
    sentByOther: boolean;
    from?: string;
    to?: string;
}
export interface RawGroupMessage {
    id: number;
    groupId: number;
    by: string;
    message: Uint8Array;
    channelId: number;
    epoch: number;
    from?: string;
}
export interface RawGroupInfo {
    id: number;
    name: string;
    description: string;
    identifier: Uint8Array;
    groupId?: number;
}
export interface RawFavouriteMessage {
    id: number;
    source: 'user' | 'group';
    messageId: number;
    other?: string;
    groupId?: number;
    channelId?: number;
    by: string;
    text: string;
    message: Uint8Array;
    messageType: number;
    epoch?: number;
    createdAt: number;
}
export type RawFavoriteMessage = RawFavouriteMessage;
export interface RawSearchResultItem {
    source: 'user' | 'group';
    messageId: number;
    groupId?: number;
    channelId?: number;
    other?: string;
    by: string;
    text: string;
    snippet: string;
    messageType: number;
    epoch?: number;
    score: number;
}
export interface MlsKeyPackageStorage {
    insert(id: Uint8Array, keyPackageData: Uint8Array): Promise<boolean> | boolean;
    delete(id: Uint8Array): Promise<boolean> | boolean;
    get(id: Uint8Array): Promise<Uint8Array | null | undefined> | Uint8Array | null | undefined;
}
export interface MlsGroupStateStorage {
    state(groupId: Uint8Array): Promise<Uint8Array | null | undefined> | Uint8Array | null | undefined;
    epoch(groupId: Uint8Array, epochId: number | bigint): Promise<Uint8Array | null | undefined> | Uint8Array | null | undefined;
    write(groupId: Uint8Array, stateData: Uint8Array, epochInserts: Record<string, Uint8Array> | Map<number | bigint, Uint8Array>, epochUpdates: Record<string, Uint8Array> | Map<number | bigint, Uint8Array>): Promise<boolean> | boolean;
    maxEpochId?(groupId: Uint8Array): Promise<number | bigint | null | undefined> | number | bigint | null | undefined;
}
export interface MlsPreSharedKeyStorage {
    get(id: Uint8Array): Promise<Uint8Array | null | undefined> | Uint8Array | null | undefined;
}
export interface UserMessageStorage {
    add(id: number | bigint, other: string, message: Uint8Array, sentByOther: boolean): Promise<void> | void;
    getLastMessagesOf?(other: string, before: number | bigint, limit: number | bigint): Promise<RawUserMessage[]>;
    get?(other: string, before: number | bigint, limit: number | bigint): Promise<RawUserMessage[]>;
}
export interface GroupMessageStorage {
    add(id: number | bigint, groupId: number | bigint, channelId: number, epoch: number, by: string, message: Uint8Array): Promise<void> | void;
    get(groupId: number | bigint, startBefore: number | bigint, limit: number): Promise<RawGroupMessage[]>;
    getLastMessageOfGroup?(groupId: number | bigint): Promise<RawGroupMessage | null | undefined>;
    deleteByGroupId?(groupId: number | bigint): Promise<void> | void;
    updateCursor?(id: number | bigint, groupId: number | bigint, epoch: number): Promise<void> | void;
}
export interface GroupInfoStorage {
    getAll?(): Promise<RawGroupInfo[]>;
    get(id: number | bigint): Promise<RawGroupInfo | null | undefined>;
    set(id: number | bigint, name: string, description: string, groupStateId: Uint8Array): Promise<void> | void;
    delete(id: number | bigint): Promise<void> | void;
}
export interface KeyValueStorage {
    get(key: string): Promise<string | null | undefined>;
    set(key: string, value: string): Promise<void> | void;
    updateLastReceivedMessageId?(lastReceivedMessageId: number | bigint): Promise<void> | void;
}
/**
 * Snapshot of the Signal (1:1) key stores, which otherwise live only in memory.
 * `save` runs after every change to the identity, prekeys or sessions; `load` once at startup.
 * The snapshot contains private keys, so store it like any other secret.
 */
export interface SignalStateStorage {
    load(): Promise<Uint8Array | null | undefined> | Uint8Array | null | undefined;
    save(snapshot: Uint8Array): Promise<void> | void;
}
export interface StorageProviders {
    signalStateStorage?: SignalStateStorage;
    mlsKeyPackageStorage?: MlsKeyPackageStorage;
    mlsGroupStateStorage?: MlsGroupStateStorage;
    mlsPreSharedKeyStorage?: MlsPreSharedKeyStorage;
    userMessageStorage?: UserMessageStorage;
    groupMessageStorage?: GroupMessageStorage;
    groupInfoStorage?: GroupInfoStorage;
    keyValueStorage?: KeyValueStorage;
}
export declare const initLogger: (filePath: string) => void;
export declare class FireflyClientNode {
    private inner;
    constructor(inner: any);
    static create(fireflyBaseUrl: string, fireflyBaseWsUrl: string, retryIntervalInMs: number, callbacksObj: any, keyStoresPathname: string, requestTimeoutInMs: number, storage?: StorageProviders): Promise<FireflyClientNode>;
    setAccessToken(token: string): void;
    checkSetup(): Promise<void>;
    initializeWithRetrying(): Promise<void>;
    isInitialized(): boolean;
    getConnectionState(): string;
    dispose(): Promise<void>;
    encryptAndSend(to: string, payload: Uint8Array | number[]): Promise<any>;
    encryptAndSendGroup(groupId: number, payload: Uint8Array | number[]): Promise<number>;
    createGroup(name: string, description?: string, settings?: number): Promise<any>;
    addGroupMember(groupId: number, username: string, roleId?: number): Promise<void>;
    kickGroupMember(groupId: number, username: string): Promise<void>;
    deleteGroup(groupId: number): Promise<void>;
    createJoinLink(groupId: number, expiresInSeconds?: number, maxUses?: number): Promise<string>;
    joinViaLink(token: string): Promise<void>;
    requestToJoin(groupId: number): Promise<void>;
    syncGroupJoinsAndReadds(groupId: number): Promise<void>;
    loadAllGroups(): Promise<void>;
    getGroupInfos(): Promise<any[]>;
    getGroupMessages(groupId: number, startBefore?: number, limit?: number): Promise<any[]>;
    getOnlineStatus(usernames: string[]): Promise<string[]>;
    readUserMessagesUpto(other: string, uptoMessageId: number): Promise<void>;
    uploadFcmToken(token?: string | null): Promise<void>;
    getConversations(token: string): Promise<any[]>;
    getGroupExtension(groupId: number): Promise<Uint8Array>;
    /** Signs a device proof payload (it must start with "gopala-monitor-v1\n") with this device's
     * MLS signature key for the group. `credential` is the device's leaf key in the group. */
    signDeviceProof(groupId: number, payload: Uint8Array): Promise<DeviceProof>;
    /** Whether `signature` over the device proof `payload` was made by the device whose leaf key is
     * `credential`, a leaf of `username` in the group's current roster. */
    verifyDeviceProof(groupId: number, username: string, credential: Uint8Array, payload: Uint8Array, signature: Uint8Array): Promise<boolean>;
    exportGroupMeetingKey(groupId: number): Promise<Uint8Array>;
    addFavourite(favourite: RawFavouriteMessage): Promise<number>;
    addFavorite(favorite: RawFavouriteMessage): Promise<number>;
    removeUserFavourite(other: string, messageId: number): Promise<boolean>;
    removeUserFavorite(other: string, messageId: number): Promise<boolean>;
    removeGroupFavourite(groupId: number, messageId: number): Promise<boolean>;
    removeGroupFavorite(groupId: number, messageId: number): Promise<boolean>;
    removeFavouriteById(favouriteId: number): Promise<boolean>;
    removeFavoriteById(favoriteId: number): Promise<boolean>;
    isUserFavourite(other: string, messageId: number): Promise<boolean>;
    isUserFavorite(other: string, messageId: number): Promise<boolean>;
    isGroupFavourite(groupId: number, messageId: number): Promise<boolean>;
    isGroupFavorite(groupId: number, messageId: number): Promise<boolean>;
    getFavourites(limit?: number, offset?: number): Promise<RawFavouriteMessage[]>;
    getFavorites(limit?: number, offset?: number): Promise<RawFavouriteMessage[]>;
    getUserFavourites(other?: string, limit?: number, offset?: number): Promise<RawFavouriteMessage[]>;
    getUserFavorites(other?: string, limit?: number, offset?: number): Promise<RawFavouriteMessage[]>;
    getGroupFavourites(groupId?: number, channelId?: number, limit?: number, offset?: number): Promise<RawFavouriteMessage[]>;
    getGroupFavorites(groupId?: number, channelId?: number, limit?: number, offset?: number): Promise<RawFavouriteMessage[]>;
}
