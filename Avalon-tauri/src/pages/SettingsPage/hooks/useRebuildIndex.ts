// 会话向量库重建：确认框 + 进度 + 结果。

import { useState } from 'react';
import { rebuildMemoryIndex } from '../../../lib/settingsApi';
import type { RebuildProgress } from '../../../types/config';
import type { ConfirmState } from '../types';

export function useRebuildIndex(requestConfirm: (state: ConfirmState) => void) {
  const [rebuilding, setRebuilding] = useState(false);
  const [rebuildProgress, setRebuildProgress] = useState<RebuildProgress | null>(null);
  const [rebuildResult, setRebuildResult] = useState<string | null>(null);

  function handleRebuild() {
    requestConfirm({
      title: '重建会话向量库',
      description: '将清空现有索引并重新扫描全部归档与活跃会话，期间检索可能短暂不可用。确定继续？',
      confirmText: '重建',
      danger: true,
      action: () => {
        void doRebuild();
      },
    });
  }

  async function doRebuild() {
    setRebuilding(true);
    setRebuildProgress(null);
    setRebuildResult(null);
    try {
      const stats = await rebuildMemoryIndex((p) => setRebuildProgress(p));
      setRebuildResult(
        `重建完成：归档 ${stats.archived_sessions}、活跃 ${stats.active_sessions}、共 ${stats.total_chunks} 块` +
          (stats.errors.length ? `，${stats.errors.length} 个错误` : ''),
      );
    } catch (e) {
      setRebuildResult(`重建失败: ${e}`);
    } finally {
      setRebuilding(false);
      setRebuildProgress(null);
    }
  }

  return { rebuilding, rebuildProgress, rebuildResult, handleRebuild };
}
