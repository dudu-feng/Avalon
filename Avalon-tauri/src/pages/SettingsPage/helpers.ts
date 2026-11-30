// 表单输入辅助。

import type { ChangeEvent } from 'react';

/** 数字输入处理器：仅在解析为有限数时更新，避免清空时被重置为 0 */
export function onNumber(updater: (n: number) => void) {
  return (e: ChangeEvent<HTMLInputElement>) => {
    const n = e.currentTarget.valueAsNumber;
    if (Number.isFinite(n)) updater(n);
  };
}
