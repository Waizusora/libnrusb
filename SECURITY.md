# Security Policy

libnrusb is under early development and is not yet recommended for security-critical or production use.

Please do not disclose exploitable USB parser, memory-safety, or device-handling vulnerabilities in public issues. Report them privately through GitHub's repository security advisory feature when available.

All descriptor input must be treated as untrusted. Fuzzing and malformed-input regression tests are required for parser changes.
