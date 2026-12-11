# 本机验证靶机（票 02 起使用）

集成测试通过三个环境变量定位靶机，缺任何一个整组跳过：

```sh
SSH_BRIDGE_TEST_HOST=127.0.0.1:2222
SSH_BRIDGE_TEST_USER=bridge
SSH_BRIDGE_TEST_PASSWORD=bridge-test-pw
SSH_BRIDGE_PASSWORD=bridge-test-pw     # 被测 daemon 读取的密码来源
```

## 本机搭建（WSL Ubuntu-24.04）

在 Windows 侧执行一次，WSL 的 root 不需要密码：

```sh
wsl -d Ubuntu-24.04 -u root -- bash -lc '
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq openssh-server
  id bridge >/dev/null 2>&1 || useradd -m -s /bin/bash bridge
  echo "bridge:bridge-test-pw" | chpasswd
  printf "Port 2222\nPasswordAuthentication yes\nKbdInteractiveAuthentication no\nPermitRootLogin no\nUsePAM yes\n" \
    > /etc/ssh/sshd_config.d/00-bridge.conf
  systemctl disable --now ssh.socket
  systemctl enable --now ssh
'
```

验证：`ss -ltnp` 看到 2222；Windows 侧 `Test-NetConnection 127.0.0.1 -Port 2222` 为 True
（WSL2 的 localhost 转发把 WSL 里的监听映射到 Windows 回环）。

注意：WSL 的 VM 在没有前台进程后约 8 秒自动关机，`127.0.0.1:2222` 的转发会随之消失，测试表现为
`connect_failed` / `os error 10061`。跑测试时用一个**有界的、脱离的**保活进程，不要用无限期后台任务：

```sh
nohup wsl.exe -d Ubuntu-24.04 -- bash -lc 'sleep 120' >/dev/null 2>&1 & disown
wsl.exe -d Ubuntu-24.04 -u root -- bash -lc 'systemctl restart ssh'
```

`sleep 120` 覆盖一次完整测试（约 35 秒）后自行退出；无限期的 `exec sleep infinity` 会被宿主当成永不结束的任务，
界面上一直显示「处理中」。这是靶机环境问题，不是被测代码的缺陷。

## CI 对齐

ubuntu runner 上不需要 WSL：直接用同一个 sshd 配置跑在容器或宿主机进程里，端口、用户、密码一致即可，
测试侧只认环境变量，不关心靶机怎么起。断线注入（票 09）在 CI 上用 `docker kill` 或重启 sshd 实现。
