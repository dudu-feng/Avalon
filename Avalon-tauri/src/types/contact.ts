/** 渠道通讯录条目：只有 id、name、remark 三个字段 */
export interface Contact {
  /** 平台原始用户 ID 或会话 chat_id */
  id: string;
  /** 显示名称；缺省时由系统按登记日期生成代称 */
  name: string;
  /** 备注，自由文本 */
  remark: string;
}

/** 通讯录记录类型 */
export type ContactKind = 'user' | 'private' | 'group';

/** 渠道键 */
export type ContactChannel = 'feishu' | 'qq' | 'wecom';

/** 读取异常时暂停绑定和写入，等待用户修复主文件并显式重读；旧版结构等待数据维护转换 */
export interface ContactStatus {
  recovery_required: boolean;
  file_path: string;
  legacy_version?: number;
}

/** 单个渠道的通讯录视图（桌面管理界面用） */
export interface ChannelView {
  channel: string;
  bot_id?: string;
  bound: boolean;
  owner_user: Contact | null;
  owner_private: Contact | null;
  users: Contact[];
  private_chats: Contact[];
  groups: Contact[];
  status: ContactStatus;
}
