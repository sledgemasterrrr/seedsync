# Rust rewrite plan

The full plan, with the feature parity inventory, architecture, reliability
model and approval status of each section, is kept as a shared doc:
https://claude.ai/artifact/VfXXWj98b2856LL69MoFpx

Each section lands as its own pull request.

| # | Section |
| --- | --- |
| 1 | Repo restructure and CI |
| 2 | Core model and storage |
| 3 | Seedbox connection and scanning |
| 4 | lftp transfer engine |
| 5 | Supervisor, queue and auto-queue |
| 6 | Web API and new UI |
| 7 | Extraction and delete |
| 8 | Native SFTP engine and benchmark |
| 9 | Packaging and migration (Docker, Unraid, Debian) |
| 10 | Hardening and release |
