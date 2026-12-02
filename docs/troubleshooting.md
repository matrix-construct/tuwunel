# Troubleshooting Tuwunel

> [!IMPORTANT]
> If you intend on asking for support and you are using Docker, **PLEASE**
> triple validate your issues are **NOT** because you have a misconfiguration in
> your Docker setup. We must remain focused on supporting Tuwunel issues and
> cannot budget our time for generic Docker support. Compose file issues or
> Dockerhub image issues are okay if they are something we can fix.

Each page collects known problems in one area, titled by the symptom you see.

- [Tuwunel and Matrix](troubleshooting/matrix.md): lost access to the admin
  room, and rooms created with federation disabled.
- [DNS](troubleshooting/dns.md): DNS problems under Docker, and "DNS No
  connections available" errors.
- [RocksDB](troubleshooting/rocksdb.md): disk space, a server that will not
  start after the disk filled or on an older CPU, and database corruption.
- [Debugging](troubleshooting/debugging.md): log levels, pinging other
  servers, allocator statistics and the Matrix RTC test tool.
