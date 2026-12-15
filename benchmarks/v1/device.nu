source env.nu
^date -u
^hostname
^uname -a
^cat /etc/os-release
^lscpu
^nproc
^grep -E '^(MemTotal|MemAvailable|SwapTotal):' /proc/meminfo
^lsblk -o NAME,SIZE,ROTA,MODEL
^df -hT .
^df -hi .
^findmnt --target . -o TARGET,FSTYPE,SOURCE,OPTIONS
^cat /proc/sys/fs/inotify/max_user_watches
^cat /proc/sys/fs/inotify/max_user_instances
^watchman --version
^kk --version
^git --version
^nu --version
^cat toolchain
^cat SHA256
^cat fingerprint
^cat main-tree
