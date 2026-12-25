import { useState } from 'react';
import {
  PageContainer,
  Card,
  Button,
  Badge,
  ConfirmDialog,
  Tabs,
} from '../../components/ui';
import { VisionSettings } from '../../components/features/settings';
import { TABS } from './constants';
import { useSettingsConfig } from './hooks/useSettingsConfig';
import { useSettingsConfirm } from './hooks/useSettingsConfirm';
import { useModelOperations } from './hooks/useModelOperations';
import { useMaintenance } from './hooks/useMaintenance';
import { ModelPanel } from './panels/ModelPanel';
import { EmbeddingPanel } from './panels/EmbeddingPanel';
import { SessionPanel } from './panels/SessionPanel';
import { ToolsPanel } from './panels/ToolsPanel';
import { ChannelPanel } from './panels/ChannelPanel';
import { StoragePanel } from './panels/StoragePanel';
import { ConfigRecoveryPanel } from './panels/ConfigRecoveryPanel';
import { MaintenancePanel } from './panels/MaintenancePanel';
import styles from './SettingsPage.module.css';

export function SettingsPage({ initialTab = 'model' }: { initialTab?: string } = {}) {
  const { config, dirty, warnings, saving, saved, update, mutate, handleSave, reload } = useSettingsConfig();
  const { confirm, requestConfirm, runConfirm, closeConfirm } = useSettingsConfirm();
  const { addModel, updateModel, removeModel, setActive } = useModelOperations(
    config,
    update,
    mutate,
    requestConfirm,
  );
  const maintenance = useMaintenance(requestConfirm);
  const [tab, setTab] = useState(initialTab);

  if (!config) {
    return (
      <PageContainer title="设置" description="加载配置中…">
        <Card variant="sunken" description="正在读取配置…" />
      </PageContainer>
    );
  }

  return (
    <PageContainer title="设置" description={tab === 'maintenance' ? '仅在你选择操作后检查或修改数据。' : '配置应用与模型调用列表，路径改动在重启后生效。'}>
      {/* 顶部工具行：标签页 + 保存 */}
      <div className={styles.toolbar}>
        <Tabs options={TABS} value={tab} onChange={setTab} />
        {(tab !== 'maintenance' || dirty) && (
          <div className={styles.actions}>
            <div className={styles.status}>
              {dirty && <Badge variant="outline">未保存</Badge>}
              {saved && !dirty && <Badge variant="muted">已保存</Badge>}
            </div>
            <Button variant="primary" onClick={handleSave} disabled={saving || !dirty || config.runtime_status?.recovery_required}>
              {saving ? '保存中…' : '保存配置'}
            </Button>
          </div>
        )}
      </div>

      <ConfigRecoveryPanel config={config} dirty={dirty} saving={saving} tab={tab} onReload={reload} requestConfirm={requestConfirm} />

      {/* 校验警告（跨标签页，始终置顶） */}
      {warnings.length > 0 && (
        <Card variant="sunken" eyebrow="校验结果" title="以下配置项需要关注">
          <ul className={styles.warningList}>
            {warnings.map((w, i) => (
              <li key={i}>{w}</li>
            ))}
          </ul>
        </Card>
      )}

      {tab === 'model' && (
        <ModelPanel
          config={config}
          update={update}
          addModel={addModel}
          updateModel={updateModel}
          removeModel={removeModel}
          setActive={setActive}
        />
      )}

      {/* 视觉：图片输入开关、视觉模型、预处理参数、外发确认 */}
      {tab === 'vision' && (
        <VisionSettings
          config={config.vision}
          models={config.models}
          activeModel={config.active_model}
          onChange={(next) => update('vision', next)}
        />
      )}

      {tab === 'embedding' && <EmbeddingPanel config={config} update={update} />}

      {tab === 'session' && <SessionPanel config={config} update={update} />}

      {tab === 'tools' && <ToolsPanel config={config} update={update} />}

      {tab === 'channel' && <ChannelPanel config={config} update={update} dirty={dirty} />}

      {tab === 'storage' && <StoragePanel config={config} update={update} />}

      {tab === 'maintenance' && (
        <MaintenancePanel maintenance={maintenance} dirty={dirty} />
      )}

      <ConfirmDialog
        open={confirm != null}
        title={confirm?.title ?? ''}
        description={confirm?.description}
        confirmText={confirm?.confirmText}
        danger={confirm?.danger}
        onConfirm={runConfirm}
        onCancel={closeConfirm}
      />
    </PageContainer>
  );
}
