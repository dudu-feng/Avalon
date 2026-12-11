// 存储标签页：向量库后端、数据目录与向量库重建。

import { Button, Card, Dropdown, ProgressBar } from '../../../components/ui';
import { PathInput } from '../../../components/features/settings';
import type { AppConfig, RebuildProgress, VectorBackend } from '../../../types/config';
import { VECTOR_BACKENDS } from '../constants';
import type { UpdateConfig } from '../types';
import styles from '../SettingsPage.module.css';

interface Props {
  config: AppConfig;
  update: UpdateConfig;
  rebuilding: boolean;
  rebuildProgress: RebuildProgress | null;
  rebuildResult: string | null;
  onRebuild: () => void;
}

export function StoragePanel({
  config,
  update,
  rebuilding,
  rebuildProgress,
  rebuildResult,
  onRebuild,
}: Props) {
  return (
    <>
      <Card eyebrow="向量库" title="后端存储" description="向量检索的后端实现。">
        <div className={styles.grid}>
          <Dropdown
            label="后端 backend"
            options={VECTOR_BACKENDS}
            value={config.vector.backend}
            onChange={(v) => update('vector', { backend: v as VectorBackend })}
          />
        </div>
      </Card>

      <Card
        eyebrow="路径"
        title="数据目录"
        description="共享数据根目录与文件目录，留空则按约定自动推导。"
      >
        <div className={styles.grid}>
          <PathInput
            label="数据根目录 data_root"
            value={config.paths.data_root}
            placeholder="留空 = 项目根下的 data/"
            onChange={(v) => update('paths', { ...config.paths, data_root: v })}
          />
          <PathInput
            label="文件目录 file_root"
            value={config.paths.file_root}
            placeholder="留空 = 项目根下的 file/"
            onChange={(v) => update('paths', { ...config.paths, file_root: v })}
          />
        </div>
        <p className={styles.hint}>
          改动需重启应用才生效 —— 会话记忆、向量库、日志的位置在启动时确定。
          默认工作区是 data_root/workspace，换了数据根目录，模型的工作区也跟着搬。
        </p>
      </Card>

      <Card
        eyebrow="维护"
        title="重建向量库"
        description="清空现有索引，重新扫描全部归档与活跃会话并入库。升级到记忆压缩 v2 后建议重建一次，让旧块按新的 embed_text / index_text 重新生成。"
      >
        <div className={styles.maintain}>
          <Button variant="secondary" size="sm" onClick={onRebuild} disabled={rebuilding}>
            {rebuilding ? '重建中…' : '重建会话向量库'}
          </Button>
          {rebuilding && (
            <div className={styles.rebuildProgress}>
              <ProgressBar
                value={
                  rebuildProgress
                    ? (rebuildProgress.processed / rebuildProgress.total) * 100
                    : undefined
                }
              />
              <p className={styles.rebuildResult}>
                {rebuildProgress
                  ? `重建中 ${rebuildProgress.processed}/${rebuildProgress.total} — ${rebuildProgress.current}`
                  : '重建中…'}
              </p>
            </div>
          )}
          {rebuildResult && <p className={styles.rebuildResult}>{rebuildResult}</p>}
        </div>
      </Card>
    </>
  );
}
