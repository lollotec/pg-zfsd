//! Bearer-token auth for the TCP listener (DESIGN.md §6). Tokens are configured as SHA-256
//! digests and compared in constant time. The Unix socket relies on file permissions
//! (mode 0660, group `pgzfsd`). Milestone M4.
