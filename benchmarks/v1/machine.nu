source env.nu
^hostname
^uname -smr
^nproc
^lscpu | lines | where {|line| $line =~ "^(Architecture|CPU\\(s\\)|Model name|Thread\\(s\\) per core|Core\\(s\\) per socket|Socket\\(s\\)|Hypervisor vendor):"} | to text | print
^grep '^MemTotal:' /proc/meminfo
^findmnt --target . -o TARGET,FSTYPE,SOURCE
^watchman --version
^git --version
^nu --version
