// 存储标签页：向量库后端与数据目录。
//
// 索引重建已迁入“数据维护”，与新加的会话块回填等维护操作放在一起。

import { Card, Dropdown } from '../../../components/ui';
import { PathInput } from '../../../components/features/settings';
import type { AppConfig, VectorBackend } from '../../../types/config';
import { VECTOR_BACKENDS } from '../constants';
import type { UpdateConfig } from '../types';
import styles from '../SettingsPage.module.css';

interface Props {
  config: AppConfig;
  update: UpdateConfig;
}

export function StoragePanel({ config, update }: Props) {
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
            placeholder="留空 = 数据根下的 file/"
            onChange={(v) => update('paths', { ...config.paths, file_root: v })}
          />
        </div>
        {config.runtime_status?.restart_required && !config.runtime_status.isolated_boot && (
          <p role="status">路径修改将在重启后生效。当前仍使用启动时的目录。</p>
        )}
        <p className={styles.hint}>
          改动需重启应用才生效 —— 会话记忆、向量库、日志的位置在启动时确定。
          默认工作区是 data_root/workspace；重启后使用新位置，应用不会自动搬移旧资料。相对路径以配置文件所在目录为基准。
        </p>
      </Card>
    </>
  );
}
