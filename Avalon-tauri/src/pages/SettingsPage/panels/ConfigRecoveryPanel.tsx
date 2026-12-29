import { Button, Card } from '../../../components/ui';
import { reloadConfig } from '../../../lib/settingsApi';
import type { AppConfig } from '../../../types/config';
import type { ConfirmState } from '../types';
import styles from '../SettingsPage.module.css';

interface Props {
  config: AppConfig;
  dirty: boolean;
  saving: boolean;
  tab: string;
  onReload: (action: () => Promise<AppConfig>) => Promise<void>;
  requestConfirm: (state: ConfirmState) => void;
}

export function ConfigRecoveryPanel({ config, dirty, saving, tab, onReload, requestConfirm }: Props) {
  const status = config.runtime_status;
  if (!status) return null;
  if (status.recovery_required) {
    function reload() {
      if (!dirty) return void onReload(reloadConfig);
      requestConfirm({
        title: '放弃未保存的配置修改？', description: '成功读取磁盘配置后，将用它替换当前草稿。',
        confirmText: '放弃草稿并重新读取', danger: true, action: () => void onReload(reloadConfig),
      });
    }
    return (
      <Card variant="sunken" title="主配置需要恢复" description="配置无法读取或已被外部修改，保存和对话已暂停。请保留原件，核对并修复文件后重新读取。">
        {status.config_path && <p>{status.config_path}</p>}
        <Button disabled={saving} onClick={reload}>重新读取主配置</Button>
      </Card>
    );
  }
  if (status.isolated_boot) return <p role="status">{config.vector.backend !== 'memory'
    ? '请在存储中将向量库后端改为 memory，保存后重启应用。'
    : '当前处于配置恢复模式，请重启应用后再对话。'}</p>;

  const credentials = status.environment_credentials.filter(key => {
    if (key === 'AVALON_LLM_API_KEY') return tab === 'model';
    if (key === 'ANYSEARCH_API_KEY') return tab === 'tools';
    return tab === 'channel';
  });
  return (
    <>
      {credentials.length > 0 && <p className={styles.hint}>
        当前使用环境变量 {credentials.join('、')}。表单仅修改磁盘中的值，环境凭据仍优先。
      </p>}
      {tab === 'channel' && (config.feishu.enabled || config.qq.enabled || config.wecom?.enabled) && status.inbound_storage_error && (
        <Card variant="sunken" title="渠道消息去重记录暂不可用" description="渠道收信已暂停，桌面对话可正常使用。请恢复记录目录的访问权限后重启渠道。">
          <p>{status.inbound_storage_error}</p>
        </Card>
      )}
    </>
  );
}
