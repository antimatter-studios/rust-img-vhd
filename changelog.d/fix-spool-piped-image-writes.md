### Fixed
- Piped writes are staged in a private temporary file before image writes begin. The command still refuses oversized input before it writes, and it streams the validated payload in fixed-size chunks. The staging volume needs free space for the pipe data.
