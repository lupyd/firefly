import { FireflyClientNode, protos, initLogger, MlsKeyPackageStorage, MlsGroupStateStorage, MlsPreSharedKeyStorage, UserMessageStorage, GroupMessageStorage, GroupInfoStorage, KeyValueStorage, SignalStateStorage, StorageProviders, RawUserMessage, RawGroupMessage, RawGroupInfo, RawFavouriteMessage, RawFavoriteMessage, RawSearchResultItem, DeviceProof } from 'firefly-client-node';
export type { MlsKeyPackageStorage, MlsGroupStateStorage, MlsPreSharedKeyStorage, UserMessageStorage, GroupMessageStorage, GroupInfoStorage, KeyValueStorage, SignalStateStorage, StorageProviders, RawUserMessage, RawGroupMessage, RawGroupInfo, RawFavouriteMessage, RawFavoriteMessage, RawSearchResultItem, DeviceProof, };
export { UserPermission, DEFAULT_GROUP_PERMISSIONS, MESSAGE_TYPE_AGENT_CARD, CHANNEL_TYPE_WORKFLOW, DEVICE_PROOF_PREFIX, } from 'firefly-client-node';
export interface ClientConfig {
    port?: number;
    redirector?: string;
    auth0Domain?: string;
    auth0ClientId?: string;
    auth0Audience?: string;
    apiBaseUrl?: string;
    wsUrl?: string;
    emulatorMode?: boolean;
    username?: string;
    sessionFile?: string;
    dbFile?: string;
    storage?: StorageProviders;
    storageProviders?: StorageProviders;
    unattended?: boolean;
    onSignInRequired?: (err: SignInRequiredError) => void;
}
export declare const EXIT_SIGN_IN_REQUIRED = 78;
export declare class SignInRequiredError extends Error {
    constructor(message: string);
}
export type BotConfig = ClientConfig;
export interface ClientContext {
    client: FireflyClient;
    sender: string;
    text: string;
    command: string;
    args: string[];
    isGroup: boolean;
    groupId: number | null;
    channelId: number | null;
    reply: (text: string) => Promise<void>;
}
export interface BotContext {
    bot: FireflyClient;
    sender: string;
    text: string;
    command: string;
    args: string[];
    isGroup: boolean;
    groupId: number | null;
    channelId: number | null;
    reply: (text: string) => Promise<void>;
}
export type CommandHandler = (ctx: ClientContext & BotContext) => Promise<void>;
export interface MemberEventContext {
    bot: FireflyClient;
    groupId: number;
    username: string;
    sendToGroup: (text: string, channelId?: number) => Promise<void>;
    sendDirect: (text: string) => Promise<void>;
}
export type MemberEventHandler = (ctx: MemberEventContext) => Promise<void> | void;
export interface GroupMember {
    username: string;
    roleId: number;
    permissions: number;
}
export interface GroupChannel {
    id: number;
    name: string;
    type: number;
}
export declare class FireflyClient {
    private config;
    private port;
    private auth0Domain;
    private auth0ClientId;
    private auth0Audience;
    private redirector;
    private redirectUri;
    private apiBaseUrl;
    private wsUrl;
    emulatorMode: boolean;
    unattended: boolean;
    private clientUsername;
    private renewing;
    private renewTimer;
    private renewDueAt;
    private renewRetryMs;
    private sessionFile;
    private dbFile;
    commands: Map<string, CommandHandler>;
    messageHandlers: Array<(ctx: ClientContext & BotContext) => Promise<void> | void>;
    groupMessageHandlers: Array<(ctx: ClientContext & BotContext) => Promise<void> | void>;
    memberJoinHandlers: MemberEventHandler[];
    memberLeaveHandlers: MemberEventHandler[];
    client: any;
    session: {
        access_token: string | null;
        refresh_token: string | null;
        expires_at: number;
        username: string | null;
    };
    constructor(options?: ClientConfig);
    command(name: string, handler: CommandHandler): void;
    onMessage(handler: (ctx: ClientContext & BotContext) => Promise<void> | void): void;
    onGroupMessage(handler: (ctx: ClientContext & BotContext) => Promise<void> | void): void;
    onMemberJoin(handler: MemberEventHandler): void;
    onMemberLeave(handler: MemberEventHandler): void;
    private _getGroupExtension;
    signDeviceProof(groupId: number, payload: Uint8Array): Promise<DeviceProof>;
    verifyDeviceProof(groupId: number, username: string, credential: Uint8Array, payload: Uint8Array, signature: Uint8Array): Promise<boolean>;
    getGroupMembers(groupId: number): Promise<GroupMember[]>;
    getGroupChannels(groupId: number): Promise<GroupChannel[]>;
    isGroupAdmin(groupId: number, username: string, permission?: number): Promise<boolean>;
    private _emitMemberEvents;
    getGroupMembersOnlineStatus(groupId: number): Promise<any>;
    readUserMessagesUpto(other: string, uptoMessageId: bigint | number): Promise<void>;
    sendUserMessage(to: string, text: string): Promise<any>;
    sendGroupMessage(groupId: number, text: string, channelId?: number): Promise<number>;
    createGroup(name: string, description?: string, settings?: number): Promise<any>;
    inviteMember(groupId: number, username: string, roleId?: number): Promise<void>;
    addGroupMember(groupId: number, username: string, roleId?: number): Promise<void>;
    kickMember(groupId: number, username: string): Promise<void>;
    kickGroupMember(groupId: number, username: string): Promise<void>;
    createJoinLink(groupId: number, expiresInSeconds?: number, maxUses?: number): Promise<string>;
    joinViaLink(linkToken: string): Promise<void>;
    requestToJoin(groupId: number): Promise<void>;
    syncGroupJoinsAndReadds(groupId: number): Promise<void>;
    getGroups(): Promise<any[]>;
    getGroupInfos(): Promise<any[]>;
    getGroupMessages(groupId: number, startBefore?: number, limit?: number): Promise<any[]>;
    getOnlineStatus(usernames: string[]): Promise<string[]>;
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
    dispose(): Promise<void>;
    private _loadSession;
    private _saveSession;
    private _exchangeCodeForTokens;
    private _refreshAccessToken;
    private _applyTokens;
    private _startOauthFlow;
    getOrRenewAccessToken(): Promise<string | null>;
    private _renew;
    private _doRenew;
    private _scheduleRenewal;
    private _renewInBackground;
    _accessTokenForClient(): string | null;
    private _signInRequired;
    _handleMessage({ text, sender, isGroup, groupId, channelId }: {
        text: string;
        sender: string;
        isGroup: boolean;
        groupId: number | null;
        channelId: number | null;
    }): Promise<void>;
    start(): Promise<void>;
}
declare const FireflyBot: typeof FireflyClient;
export { FireflyBot, initLogger };
export { FireflyClientNode, protos };
export * from "./service";
