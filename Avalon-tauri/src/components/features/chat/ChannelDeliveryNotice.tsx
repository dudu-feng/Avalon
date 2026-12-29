import { useEffect, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import { Button, Card } from '../../ui';
import styles from './ChannelDeliveryNotice.module.css';

interface ChannelDeliveryWarning {
  run_id: string;
  channel: string;
  message: string;
}

/** 常驻 App，切换页面时保留未确认的投递提醒，直到用户关闭。 */
export function ChannelDeliveryNotice({ onOpenChat }: { onOpenChat: () => void }) {
  const [visible, setVisible] = useState(false);

  useEffect(() => {
    let active = true;
    let unlisten: (() => void) | undefined;
    listen<ChannelDeliveryWarning>('channel-delivery-warning', event => {
      if (active && event.payload?.channel === 'wecom') setVisible(true);
    }).then(stop => {
      if (active) unlisten = stop;
      else stop();
    }).catch(() => {
      if (active) console.error('订阅渠道投递提醒失败');
    });
    return () => {
      active = false;
      unlisten?.();
    };
  }, []);

  if (!visible) return null;
  return (
    <Card className={styles.notice} role="alert">
      <p className={styles.message}>企业微信回复未送达或送达未确认，请核对会话和企微记录，勿重复发送。</p>
      <div className={styles.actions}>
        <Button variant="secondary" size="sm" onClick={onOpenChat}>查看会话</Button>
        <Button variant="ghost" size="sm" onClick={() => setVisible(false)} aria-label="关闭企微投递提醒">关闭</Button>
      </div>
    </Card>
  );
}
