// 按渠道管理通讯录命令的接口封装（桌面管理页用）

import { invoke } from '@tauri-apps/api/core';
import type { ChannelView, Contact, ContactChannel, ContactKind } from '../types/contact';

/** 读取单个渠道的通讯录视图与状态 */
export async function listContacts(channel: ContactChannel): Promise<ChannelView> {
  return invoke<ChannelView>('list_contacts', { channel });
}

/** 显式重读已修复的主文件；失败继续保持待恢复状态 */
export async function reloadContacts(): Promise<void> {
  return invoke<void>('reload_contacts');
}

/** 按渠道、类型和原始 ID 局部更新名称或备注（至少提供一个；空备注表示清空） */
export async function updateContact(
  channel: ContactChannel,
  kind: ContactKind,
  id: string,
  fields: { name?: string; remark?: string },
): Promise<Contact> {
  return invoke<Contact>('update_contact', {
    channel,
    kind,
    id,
    name: fields.name ?? null,
    remark: fields.remark ?? null,
  });
}

/** 删除单条普通记录；主人与主人私聊请在渠道设置中成对解绑 */
export async function deleteContact(
  channel: ContactChannel,
  kind: ContactKind,
  id: string,
): Promise<void> {
  return invoke<void>('delete_contact', { channel, kind, id });
}
