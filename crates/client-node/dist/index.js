"use strict";
var __createBinding = (this && this.__createBinding) || (Object.create ? (function(o, m, k, k2) {
    if (k2 === undefined) k2 = k;
    var desc = Object.getOwnPropertyDescriptor(m, k);
    if (!desc || ("get" in desc ? !m.__esModule : desc.writable || desc.configurable)) {
      desc = { enumerable: true, get: function() { return m[k]; } };
    }
    Object.defineProperty(o, k2, desc);
}) : (function(o, m, k, k2) {
    if (k2 === undefined) k2 = k;
    o[k2] = m[k];
}));
var __setModuleDefault = (this && this.__setModuleDefault) || (Object.create ? (function(o, v) {
    Object.defineProperty(o, "default", { enumerable: true, value: v });
}) : function(o, v) {
    o["default"] = v;
});
var __importStar = (this && this.__importStar) || (function () {
    var ownKeys = function(o) {
        ownKeys = Object.getOwnPropertyNames || function (o) {
            var ar = [];
            for (var k in o) if (Object.prototype.hasOwnProperty.call(o, k)) ar[ar.length] = k;
            return ar;
        };
        return ownKeys(o);
    };
    return function (mod) {
        if (mod && mod.__esModule) return mod;
        var result = {};
        if (mod != null) for (var k = ownKeys(mod), i = 0; i < k.length; i++) if (k[i] !== "default") __createBinding(result, mod, k[i]);
        __setModuleDefault(result, mod);
        return result;
    };
})();
Object.defineProperty(exports, "__esModule", { value: true });
exports.FireflyClientNode = exports.initLogger = exports.DEVICE_PROOF_PREFIX = exports.CHANNEL_TYPE_WORKFLOW = exports.MESSAGE_TYPE_AGENT_CARD = exports.DEFAULT_GROUP_PERMISSIONS = exports.UserPermission = exports.protos = void 0;
// @ts-ignore
const wasmPkg = __importStar(require("../wasm/firefly_client_node.js"));
exports.protos = __importStar(require("./protos/message"));
/** Group/channel permission bits. Existing values and wire masks are unchanged. */
var UserPermission;
(function (UserPermission) {
    UserPermission[UserPermission["SeeMessage"] = 1] = "SeeMessage";
    UserPermission[UserPermission["PinMessage"] = 2] = "PinMessage";
    UserPermission[UserPermission["AddMessage"] = 4] = "AddMessage";
    UserPermission[UserPermission["ManageChannel"] = 8] = "ManageChannel";
    UserPermission[UserPermission["ManageRole"] = 16] = "ManageRole";
    UserPermission[UserPermission["ManageMember"] = 32] = "ManageMember";
    UserPermission[UserPermission["ManageGroup"] = 64] = "ManageGroup";
    UserPermission[UserPermission["NullPermission"] = 128] = "NullPermission";
})(UserPermission || (exports.UserPermission = UserPermission = {}));
exports.DEFAULT_GROUP_PERMISSIONS = UserPermission.SeeMessage | UserPermission.AddMessage;
/** `GroupMessageInner.message_type` bit of an agent card (firefly_protos::MESSAGE_TYPE_AGENT_CARD). */
exports.MESSAGE_TYPE_AGENT_CARD = 1 << 3;
/** Group channel kind of a workflow channel (firefly_core::config::CHANNEL_TYPE_WORKFLOW). */
exports.CHANNEL_TYPE_WORKFLOW = 3;
/** Every device proof payload starts with exactly this. */
exports.DEVICE_PROOF_PREFIX = 'gopala-monitor-v1\n';
const initLogger = (filePath) => {
    // The wasm export is `initLogger` (js_name); keep `init_logger` as a fallback for older builds.
    const init = wasmPkg.initLogger ?? wasmPkg.init_logger;
    if (typeof init === 'function') {
        init(filePath);
    }
};
exports.initLogger = initLogger;
class FireflyClientNode {
    inner;
    constructor(inner) {
        this.inner = inner;
    }
    static async create(fireflyBaseUrl, fireflyBaseWsUrl, retryIntervalInMs, callbacksObj, keyStoresPathname, requestTimeoutInMs, storage) {
        const cb = { ...callbacksObj };
        if (storage) {
            cb.storageProviders = storage;
        }
        const raw = await wasmPkg.FireflyClientNode.create(fireflyBaseUrl, fireflyBaseWsUrl, retryIntervalInMs, cb, keyStoresPathname, requestTimeoutInMs);
        return new FireflyClientNode(raw);
    }
    setAccessToken(token) {
        this.inner.setAccessToken(token);
    }
    async checkSetup() {
        return await this.inner.checkSetup();
    }
    async initializeWithRetrying() {
        return await this.inner.initializeWithRetrying();
    }
    isInitialized() {
        return this.inner.isInitialized();
    }
    getConnectionState() {
        return this.inner.getConnectionState();
    }
    async dispose() {
        return await this.inner.dispose();
    }
    async encryptAndSend(to, payload) {
        const arr = payload instanceof Uint8Array ? payload : new Uint8Array(payload);
        return await this.inner.encryptAndSend(to, arr);
    }
    async encryptAndSendGroup(groupId, payload) {
        const arr = payload instanceof Uint8Array ? payload : new Uint8Array(payload);
        return await this.inner.encryptAndSendGroup(groupId, arr);
    }
    async createGroup(name, description = '', settings) {
        return await this.inner.createGroup(name, description, settings ?? null);
    }
    async addGroupMember(groupId, username, roleId = 1) {
        return await this.inner.addGroupMember(groupId, username, roleId);
    }
    async kickGroupMember(groupId, username) {
        return await this.inner.kickGroupMember(groupId, username);
    }
    async deleteGroup(groupId) {
        return await this.inner.deleteGroup(groupId);
    }
    async createJoinLink(groupId, expiresInSeconds = 86400, maxUses = 100) {
        return await this.inner.createJoinLink(groupId, expiresInSeconds, maxUses);
    }
    async joinViaLink(token) {
        return await this.inner.joinViaLink(token);
    }
    async requestToJoin(groupId) {
        return await this.inner.requestToJoin(groupId);
    }
    async syncGroupJoinsAndReadds(groupId) {
        return await this.inner.syncGroupJoinsAndReadds(groupId);
    }
    async loadAllGroups() {
        return await this.inner.loadAllGroups();
    }
    async getGroupInfos() {
        return await this.inner.getGroupInfos();
    }
    async getGroupMessages(groupId, startBefore = 0, limit = 50) {
        return await this.inner.getGroupMessages(groupId, startBefore, limit);
    }
    async getOnlineStatus(usernames) {
        return await this.inner.getOnlineStatus(usernames);
    }
    async readUserMessagesUpto(other, uptoMessageId) {
        return await this.inner.readUserMessagesUpto(other, uptoMessageId);
    }
    async uploadFcmToken(token) {
        return await this.inner.uploadFcmToken(token ?? null);
    }
    async getConversations(token) {
        return await this.inner.getConversations(token);
    }
    async getGroupExtension(groupId) {
        return await this.inner.getGroupExtension(groupId);
    }
    /** Signs a device proof payload (it must start with "gopala-monitor-v1\n") with this device's
     * MLS signature key for the group. `credential` is the device's leaf key in the group. */
    async signDeviceProof(groupId, payload) {
        return await this.inner.signDeviceProof(groupId, payload);
    }
    /** Whether `signature` over the device proof `payload` was made by the device whose leaf key is
     * `credential`, a leaf of `username` in the group's current roster. */
    async verifyDeviceProof(groupId, username, credential, payload, signature) {
        return await this.inner.verifyDeviceProof(groupId, username, credential, payload, signature);
    }
    async exportGroupMeetingKey(groupId) {
        return await this.inner.exportGroupMeetingKey(groupId);
    }
    async addFavourite(favourite) {
        return await this.inner.addFavourite(favourite);
    }
    async addFavorite(favorite) {
        return await this.addFavourite(favorite);
    }
    async removeUserFavourite(other, messageId) {
        return await this.inner.removeUserFavourite(other, messageId);
    }
    async removeUserFavorite(other, messageId) {
        return await this.removeUserFavourite(other, messageId);
    }
    async removeGroupFavourite(groupId, messageId) {
        return await this.inner.removeGroupFavourite(groupId, messageId);
    }
    async removeGroupFavorite(groupId, messageId) {
        return await this.removeGroupFavourite(groupId, messageId);
    }
    async removeFavouriteById(favouriteId) {
        return await this.inner.removeFavouriteById(favouriteId);
    }
    async removeFavoriteById(favoriteId) {
        return await this.removeFavouriteById(favoriteId);
    }
    async isUserFavourite(other, messageId) {
        return await this.inner.isUserFavourite(other, messageId);
    }
    async isUserFavorite(other, messageId) {
        return await this.isUserFavourite(other, messageId);
    }
    async isGroupFavourite(groupId, messageId) {
        return await this.inner.isGroupFavourite(groupId, messageId);
    }
    async isGroupFavorite(groupId, messageId) {
        return await this.isGroupFavourite(groupId, messageId);
    }
    async getFavourites(limit = 50, offset = 0) {
        return await this.inner.getFavourites(limit, offset);
    }
    async getFavorites(limit = 50, offset = 0) {
        return await this.getFavourites(limit, offset);
    }
    async getUserFavourites(other, limit = 50, offset = 0) {
        return await this.inner.getUserFavourites(other ?? null, limit, offset);
    }
    async getUserFavorites(other, limit = 50, offset = 0) {
        return await this.getUserFavourites(other, limit, offset);
    }
    async getGroupFavourites(groupId, channelId, limit = 50, offset = 0) {
        return await this.inner.getGroupFavourites(groupId ?? null, channelId ?? null, limit, offset);
    }
    async getGroupFavorites(groupId, channelId, limit = 50, offset = 0) {
        return await this.getGroupFavourites(groupId, channelId, limit, offset);
    }
}
exports.FireflyClientNode = FireflyClientNode;
