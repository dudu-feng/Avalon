// 通用确认框状态：删除模型、重建向量库共用。

import { useState } from 'react';
import type { ConfirmState } from '../types';

export function useSettingsConfirm() {
  const [confirm, setConfirm] = useState<ConfirmState | null>(null);

  function runConfirm() {
    confirm?.action();
    setConfirm(null);
  }

  function closeConfirm() {
    setConfirm(null);
  }

  return { confirm, requestConfirm: setConfirm, runConfirm, closeConfirm };
}
