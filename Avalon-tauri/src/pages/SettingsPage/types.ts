// 设置页内部共享类型。

import type { AppConfig } from '../../types/config';

/** 更新单个配置字段：内部统一走 mutate，保证 dirty / saved 同步 */
export type UpdateConfig = <K extends keyof AppConfig>(key: K, value: AppConfig[K]) => void;

/** 直接改写配置对象：用于删除模型等需要同时调整多个字段的操作 */
export type MutateConfig = (fn: (config: AppConfig) => AppConfig) => void;

/** 待确认操作：一次性驱动 ConfirmDialog 的确认框内容与回调 */
export interface ConfirmState {
  title: string;
  description?: string;
  confirmText?: string;
  danger?: boolean;
  action: () => void;
}
