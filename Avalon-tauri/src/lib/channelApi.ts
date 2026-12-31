// 渠道对接命令的接口封装
//
// 注意：start / testConnection 读的都是「已保存到 Avalon-config.toml 的配置」，
// 不是设置页里正在编辑的草稿。改完配置必须先保存再调，否则用的还是旧值。

import { invoke } from '@tauri-apps/api/core';
import type { ChannelBinding, ChannelStatus } from '../types/config';

/** 启动飞书渠道。已在运行则先停后启，改完配置保存后直接调它即可生效 */
export async function startFeishu(): Promise<void> {
  return invoke<void>('feishu_start');
}

/** 停止飞书渠道 */
export async function stopFeishu(): Promise<void> {
  return invoke<void>('feishu_stop');
}

/** 查询飞书渠道当前状态 */
export async function getFeishuStatus(): Promise<ChannelStatus> {
  return invoke<ChannelStatus>('feishu_status');
}

/** 测试凭证：只做一次端点协商，不建立长连接，也不影响正在运行的渠道 */
export async function testFeishuConnection(): Promise<void> {
  return invoke<void>('feishu_test_connection');
}

/** 启动 QQ 渠道。已在运行则先停后启 */
export async function startQq(): Promise<void> {
  return invoke<void>('qq_start');
}

/** 停止 QQ 渠道 */
export async function stopQq(): Promise<void> {
  return invoke<void>('qq_stop');
}

/** 查询 QQ 渠道当前状态 */
export async function getQqStatus(): Promise<ChannelStatus> {
  return invoke<ChannelStatus>('qq_status');
}

/** 测试 QQ 凭证：取一次 token 与网关地址，不建立长连接 */
export async function testQqConnection(): Promise<void> {
  return invoke<void>('qq_test_connection');
}

/** 使用已保存配置连接企业微信，以订阅回执确认连接。 */
export async function startWecom(): Promise<void> {
  return invoke<void>('wecom_start');
}

export async function stopWecom(): Promise<void> {
  return invoke<void>('wecom_stop');
}

export async function getWecomStatus(): Promise<ChannelStatus> {
  return invoke<ChannelStatus>('wecom_status');
}

/** 统一读取渠道当前主人绑定与配对码状态。 */
export async function getChannelBinding(channel: string): Promise<ChannelBinding> {
  return invoke<ChannelBinding>('channel_binding', { channel });
}

/** 统一生成当前渠道连接实例五分钟有效的一次性配对码。 */
export async function pairChannel(channel: string): Promise<ChannelBinding> {
  return invoke<ChannelBinding>('channel_pair', { channel });
}

/** 统一解绑渠道主人用户与主人私聊（企业微信仅当前机器人范围）。 */
export async function unbindChannel(channel: string): Promise<void> {
  return invoke<void>('channel_unbind', { channel });
}
