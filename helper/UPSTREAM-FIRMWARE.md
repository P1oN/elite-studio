# Xbox firmware update protocol

The GIP/UFU implementation and simulator in `src/gip/` come from [xboxctl, 06020198](https://github.com/bb441db/xboxctl/tree/06020198c8d05d81a7e4bcfbe7cb8a6a5d6f67b3/src/gip) under the [0BSD license](LICENSE-xboxctl).

Elite Studio supplies its own Microsoft catalog client, USB transport, controller identity checks, update confirmation and post-reboot verification. The local UFU changes match GetVersion and ACK packets to their requests, bound packet waits, validate the package entry ranges and reject downgrades.
