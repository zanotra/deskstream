# Security policy

## Report a vulnerability privately

Use [GitHub private vulnerability reporting](https://github.com/zanotra/deskstream/security/advisories/new). You can also open the repository’s **Security** tab and choose **Report a vulnerability** when available. If the option is missing, please keep the details private until reporting is available.

Do not post a suspected vulnerability in an issue, discussion or pull request. This includes unexpected access to a desktop, input, files or clipboard, connections that survive unpairing, and an update that installs a build deskstream did not publish.

Include the deskstream version or commit, host and client operating systems, what access was needed, the smallest steps to reproduce the problem and the impact. Use only systems and test data you control.

Remove pairing PINs, private keys, device identifiers, addresses, clipboard contents and personal data from attachments. Never upload your deskstream data directory.

## Versions

Report issues in the latest release or the main branch. If you found a problem in an older version, include that version. You do not need to repeat an unsafe test on a newer build.

## If you suspect unwanted access

Disconnect the session and turn off **Allow connections to this device** under **Settings > Host**. If you installed the Windows host service, stop that service as well. [Remove unfamiliar pairings](docs/guide.md#manage-pairings) before enabling hosting again.
