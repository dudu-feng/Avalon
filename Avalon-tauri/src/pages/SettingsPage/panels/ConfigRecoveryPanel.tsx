import { useState } from 'react';
import { Button, Card } from '../../../components/ui';
import { confirmInboundStorage, reloadConfig } from '../../../lib/settingsApi';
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
  const [roots, setRoots] = useState('');
  const [confirmed, setConfirmed] = useState(false);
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
      {tab === 'channel' && (config.feishu.enabled || config.qq.enabled) && status.inbound_confirmation_required && (
        <Card variant="sunken" title="确认旧版消息领取位置" description="为避免重复处理旧消息，渠道收信已暂停。桌面对话可正常使用。">
          <p>请列出曾启动旧版 Avalon 的全部工作目录，每行一个绝对路径。无法确认所有位置时，请保留暂停状态。</p>
          <div className={styles.subsection}>
            <label>旧启动目录<br /><textarea rows={4} value={roots} onChange={e => { setRoots(e.currentTarget.value); setConfirmed(false); }} /></label>
            <label><input type="checkbox" checked={confirmed} onChange={e => setConfirmed(e.currentTarget.checked)} />我已保全并核对全部旧启动目录。留空表示确认没有旧记录。</label>
            {dirty && <span>请先保存配置，再确认领取位置。</span>}
            <div><Button disabled={!confirmed || saving || dirty} onClick={() => void onReload(() => confirmInboundStorage(roots.split(/\r?\n/).map(p => p.trim()).filter(Boolean)))}>确认领取位置</Button></div>
          </div>
        </Card>
      )}
    </>
  );
}
