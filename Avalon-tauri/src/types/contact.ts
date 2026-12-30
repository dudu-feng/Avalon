/** 渠道通讯录条目：只有 id / name / profile 三个字段 */
export interface Contact {
  /** 规范 id，带渠道前缀，如 feishu:ou_xxx / qq:xxx */
  id: string;
  /** 显示名 */
  name: string;
  /** 用户画像，自由文本 */
  profile: string;
}

/** 渠道主人绑定 */
export interface OwnerContact {
  /** 规范 id，带渠道前缀，如 feishu:ou_xxx / qq:xxx */
  id: string;
  /** 昵称；飞书事件可能拿不到，允许为空 */
  name: string;
  /** 企业微信主人所属的机器人范围；其他渠道不使用 */
  bot_id?: string;
}

/** 读取异常时暂停绑定和写入，等待用户修复主文件并显式重读 */
export interface ContactStatus {
  recovery_required: boolean;
  file_path: string;
  pending_owner_channels?: string[];
}

/** 通讯录列表结果：owners 按渠道名（feishu / qq / wecom）索引 */
export interface ContactList {
  total: number;
  users: Contact[];
  owners: Record<string, OwnerContact>;
  status: ContactStatus;
}
