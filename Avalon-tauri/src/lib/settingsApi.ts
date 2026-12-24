// 后端配置管理命令的接口封装
//
// 组件不直接 invoke，而是通过这里的语义化函数调用。
// Tauri 命令参数默认 camelCase，与 Rust 端 snake_case 自动映射。

import { invoke } from '@tauri-apps/api/core';
import type { AppConfig } from '../types/config';

/** 获取当前配置快照 */
export async function getConfig(): Promise<AppConfig> {
  return invoke<AppConfig>('get_config');
}

/** 显式读取用户修复后的主文件，保留其他副本。 */
export async function reloadConfig(): Promise<AppConfig> {
  return invoke<AppConfig>('reload_config');
}

/** 确认已核对所有旧启动目录，只登记读取位置。 */
export async function confirmInboundStorage(legacyLaunchRoots: string[]): Promise<AppConfig> {
  return invoke<AppConfig>('confirm_inbound_storage', { legacyLaunchRoots });
}

/** 保存配置（整体写回 Avalon-config.toml），返回校验警告列表 */
export async function saveConfig(config: AppConfig): Promise<string[]> {
  return invoke<string[]>('save_config', { newConfig: config });
}

/** 切换活跃模型（校验存在后写回配置），返回校验警告列表 */
export async function setActiveModel(name: string): Promise<string[]> {
  return invoke<string[]>('set_active_model', { name });
}

/** 校验当前配置，返回警告列表 */
export async function validateConfig(): Promise<string[]> {
  return invoke<string[]>('validate_config');
}
