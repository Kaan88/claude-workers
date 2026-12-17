# Legacy bridge fixtures

Captured from commit 8a53344606bddcc5538ec12952451e60569fa576 using the synthetic inputs in `../interop.rs`. The MCP responses preserve wire order and spacing; the server version is replaced with `<version>`.

Configuration fixtures store the generated text, traversal order and serialized synthetic provider values. The digest includes absolute paths, so the test combines those fixture bytes with its temporary directory names. The fixture capture checked all six digests against the old generator. Review intentional protocol changes before updating these files.
