# Changelog

The entries up to 0.1.13 were written in German and translated afterwards. The
commits and pull requests they link to still carry their original subjects,
which is why a link may lead somewhere that reads differently.

## [0.3.0](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.29...devserial-v0.3.0) (2026-12-31)


### Features

* **apple:** integrate native SwiftUI clients and verify release versions ([#249](https://github.com/metaneutrons/devserial/issues/249)) ([2b04843](https://github.com/metaneutrons/devserial/commit/2b04843754f8a3ee9266f6528e2c5621b43add3d))

## [0.2.29](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.28...devserial-v0.2.29) (2026-12-30)


### Bug Fixes

* **appstore:** automate the export compliance answer for iOS and macOS ([#246](https://github.com/metaneutrons/devserial/issues/246)) ([c090330](https://github.com/metaneutrons/devserial/commit/c09033085318f56585f45eb11176f22c2bcf874d))

## [0.2.28](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.27...devserial-v0.2.28) (2026-12-30)


### Bug Fixes

* **release:** install declared runtime dependencies before both AUR builds ([#244](https://github.com/metaneutrons/devserial/issues/244)) ([d92da41](https://github.com/metaneutrons/devserial/commit/d92da41bddb6499de27bc352b1f8c9ee908e84c7))

## [0.2.27](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.26...devserial-v0.2.27) (2026-12-30)


### Bug Fixes

* **appstore:** declare the bundled SSH encryption for export compliance ([#216](https://github.com/metaneutrons/devserial/issues/216)) ([6ea474a](https://github.com/metaneutrons/devserial/commit/6ea474a260c720443cf647788eb81a12befc7cf7))
* **release:** serve Sparkle ZIPs from GitHub and preserve legacy feeds ([#242](https://github.com/metaneutrons/devserial/issues/242)) ([bb15be4](https://github.com/metaneutrons/devserial/commit/bb15be4c4442a7a224d7c5313bb43f12961eeab5))

## [0.2.26](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.25...devserial-v0.2.26) (2026-12-27)


### Bug Fixes

* **deps:** update all dependencies to the latest stable versions ([#237](https://github.com/metaneutrons/devserial/issues/237)) ([d1122cc](https://github.com/metaneutrons/devserial/commit/d1122cc25eba8436735b8055e6eb1ffcb27f34eb))

## [0.2.25](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.24...devserial-v0.2.25) (2026-12-18)


### Bug Fixes

* **release:** bump the iOS lock file together with the version ([#230](https://github.com/metaneutrons/devserial/issues/230)) ([2424f2e](https://github.com/metaneutrons/devserial/commit/2424f2e8b09c1f95dabe23e1b7d7c1aad9732c86))

## [0.2.24](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.23...devserial-v0.2.24) (2026-12-18)


### Features

* **demo:** say on the board that any login works ([72fb8b0](https://github.com/metaneutrons/devserial/commit/72fb8b0ddad6f5e3769a97c4572aad22fa403380))
* **gui:** fit the monitor to an iPhone and open it to screen readers ([72fb8b0](https://github.com/metaneutrons/devserial/commit/72fb8b0ddad6f5e3769a97c4572aad22fa403380))
* **gui:** make the demo board easy to find and open ([72fb8b0](https://github.com/metaneutrons/devserial/commit/72fb8b0ddad6f5e3769a97c4572aad22fa403380))
* **gui:** native file panels, and a transfer dialog that reaches the daemon ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))
* read raw bytes over the CLI, HTTP and MCP ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))


### Bug Fixes

* address the findings of the December audit ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))
* bound connections per address over SSH and in total over HTTPS ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))
* bound plain HTTP connections on loopback ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))
* **gui:** ask the daemon off the frame thread everywhere ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))
* hold file paths of HTTP requests on a network bind to the files directory ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))
* **ios:** send with the Return key of the keyboard ([72fb8b0](https://github.com/metaneutrons/devserial/commit/72fb8b0ddad6f5e3769a97c4572aad22fa403380))
* keep finished transfers and flash reads, resolve MCP paths ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))
* keep long work off the frame threads of the GUI and the TUI ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))
* keep parent steps when making a path absolute on Windows ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))
* keep the line and byte totals in triggers instead of scanning the capture ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))
* keep the MCP change notifier from starting a stopped daemon ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))
* **macos:** drop the private window server calls App Review rejects ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))
* **modem:** check block order, offsets and sizes on receive ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))
* refuse a second exclusive operation on a port instead of taking it away ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))
* **release:** skip a package App Store Connect already has on a rerun ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))
* wait for ports missing at start and follow a device that moved after an ESP operation ([02a689c](https://github.com/metaneutrons/devserial/commit/02a689c3adce82b4470479cacf90fd6af847ac95))

## [0.2.23](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.22...devserial-v0.2.23) (2026-12-17)


### Features

* **gui:** Cmd+L for the send field and a searchable send history ([9ada66d](https://github.com/metaneutrons/devserial/commit/9ada66d80cc39bf94af9bf8bb3e4d9501f7b5aac))
* **ios:** list Cmd+F, Cmd+L and Cmd+Y while Cmd is held on an iPad ([9ada66d](https://github.com/metaneutrons/devserial/commit/9ada66d80cc39bf94af9bf8bb3e4d9501f7b5aac))


### Bug Fixes

* **engine:** keep sent commands without their line ending in the history ([9ada66d](https://github.com/metaneutrons/devserial/commit/9ada66d80cc39bf94af9bf8bb3e4d9501f7b5aac))
* **history:** keep the answer to a password prompt out of the send history ([9ada66d](https://github.com/metaneutrons/devserial/commit/9ada66d80cc39bf94af9bf8bb3e4d9501f7b5aac))

## [0.2.22](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.21...devserial-v0.2.22) (2026-12-16)


### Features

* a built-in demo port with a simulated Linux board ([#211](https://github.com/metaneutrons/devserial/issues/211)) ([985a460](https://github.com/metaneutrons/devserial/commit/985a46058845b0cebade75dd0bb3ee32d1083dec))


### Bug Fixes

* **ios:** pinch-zoom by the spread of the fingers in pixels ([#213](https://github.com/metaneutrons/devserial/issues/213)) ([8c49959](https://github.com/metaneutrons/devserial/commit/8c49959bbe5719a923f0c362778e8dbff93b8312))
* **monitor:** keep the toolbar and status bar inside the window ([#212](https://github.com/metaneutrons/devserial/issues/212)) ([59acbc7](https://github.com/metaneutrons/devserial/commit/59acbc7670ea464e40ecd80677d4ca174424f8ba))
* **release:** stop when the store p12 holds an identity name twice ([#214](https://github.com/metaneutrons/devserial/issues/214)) ([d3dcbd7](https://github.com/metaneutrons/devserial/commit/d3dcbd7f0e01eafcd846e07819029116d7ab79eb))

## [0.2.21](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.20...devserial-v0.2.21) (2026-12-14)


### Features

* **ios:** run devserial as an iPhone and iPad app and ship it to the App Store ([#207](https://github.com/metaneutrons/devserial/issues/207)) ([6a83613](https://github.com/metaneutrons/devserial/commit/6a83613db3a145dc5539ae44337b88de7556fe1b))
* **release:** build a Mac App Store bundle without Sparkle ([#203](https://github.com/metaneutrons/devserial/issues/203)) ([6ef19ce](https://github.com/metaneutrons/devserial/commit/6ef19ce1a6326325fbd0fa1b66bb5b849811522e))
* **release:** sign and upload the Mac App Store build, keep the client key in the app's keychain ([#205](https://github.com/metaneutrons/devserial/issues/205)) ([df3e719](https://github.com/metaneutrons/devserial/commit/df3e719ba09b1f11c65d46c4dcd93d5df33c66f1))
* **ssh:** pair by a typed code with SPAKE2 ([#206](https://github.com/metaneutrons/devserial/issues/206)) ([dd6a2ca](https://github.com/metaneutrons/devserial/commit/dd6a2ca82971fc8d0a28a106587a23a7bdcc1fc4))

## [0.2.20](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.19...devserial-v0.2.20) (2026-12-13)


### Features

* **discovery:** announce the daemon over mDNS and attach windows over SSH ([#199](https://github.com/metaneutrons/devserial/issues/199)) ([0612029](https://github.com/metaneutrons/devserial/commit/06120295faa5ad44e8062fe53ac3603aa07f92f2))
* **remote:** let the daemon run its own SSH server ([#201](https://github.com/metaneutrons/devserial/issues/201)) ([38d11f5](https://github.com/metaneutrons/devserial/commit/38d11f52ac1b5c7b29bdad07068f4c4c2fe20ec3))
* **rest:** serve over TLS and refuse a network bind without it ([#200](https://github.com/metaneutrons/devserial/issues/200)) ([8d50863](https://github.com/metaneutrons/devserial/commit/8d50863e3c439e92d610895be4f14ea0ba2334d5))
* show prompts as they arrive, send empty lines, interpret control codes ([#197](https://github.com/metaneutrons/devserial/issues/197)) ([5c620e0](https://github.com/metaneutrons/devserial/commit/5c620e003c55c879dba309ba5709c42e62e3bc93))
* terminal mode per port, shown in both monitors and driven over MCP and HTTP ([#202](https://github.com/metaneutrons/devserial/issues/202)) ([52decb2](https://github.com/metaneutrons/devserial/commit/52decb26140e1205c03d8218d1b368e0c0315d2b))


### Bug Fixes

* **deps:** update serde and serde_json to unblock cargo deny ([#195](https://github.com/metaneutrons/devserial/issues/195)) ([4e8d5b3](https://github.com/metaneutrons/devserial/commit/4e8d5b3899ff9fcbcfb1a9b5b8bda5ec32dfc4a3))

## [0.2.19](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.18...devserial-v0.2.19) (2026-12-06)


### Features

* **esp:** read the flash into a file ([#181](https://github.com/metaneutrons/devserial/issues/181)) ([6b2eb87](https://github.com/metaneutrons/devserial/commit/6b2eb87f11b1dbb8965c91b993cdb54331dba9c8))
* **remote:** reach the daemon of another machine over SSH ([9cf7049](https://github.com/metaneutrons/devserial/commit/9cf704969bb3af46be5e2d55ee9b194c342bb325))


### Bug Fixes

* **deps:** update rmcp and rusqlite for two advisories ([#182](https://github.com/metaneutrons/devserial/issues/182)) ([f6e5451](https://github.com/metaneutrons/devserial/commit/f6e54513cd8ac6887c50cda4192b9dbe380e5049))
* **line-ending:** send CR for Enter by default ([9cf7049](https://github.com/metaneutrons/devserial/commit/9cf704969bb3af46be5e2d55ee9b194c342bb325))

## [0.2.18](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.17...devserial-v0.2.18) (2026-11-07)


### Features

* **esp:** choose the layout and the flash settings of a flash ([#176](https://github.com/metaneutrons/devserial/issues/176)) ([df216e1](https://github.com/metaneutrons/devserial/commit/df216e178f9ce77b9a0897041409bf8992f1d900)), closes [#169](https://github.com/metaneutrons/devserial/issues/169)


### Bug Fixes

* **esp:** name the reset, refuse a non-ELF before it, follow a device that moves ([#173](https://github.com/metaneutrons/devserial/issues/173)) ([15114f2](https://github.com/metaneutrons/devserial/commit/15114f2ee6dabb0ee1f35cde607c8e429d51c5e7))

## [0.2.17](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.16...devserial-v0.2.17) (2026-11-07)


### Bug Fixes

* **esp:** expose native USB reset strategy ([#170](https://github.com/metaneutrons/devserial/issues/170)) ([d46b3c0](https://github.com/metaneutrons/devserial/commit/d46b3c098972bc7d096ae8562765df4b5c438f2c)), closes [#169](https://github.com/metaneutrons/devserial/issues/169)

## [0.2.16](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.15...devserial-v0.2.16) (2026-10-15)


### Features

* **tui:** delete the lines above or below a marked line, as the window does ([#156](https://github.com/metaneutrons/devserial/issues/156)) ([5c69cc1](https://github.com/metaneutrons/devserial/commit/5c69cc1fcaf40d386b4336e3070ba41d259af170))


### Bug Fixes

* **ipc:** say that a port is not open and how to open it, instead of 'not found' ([#158](https://github.com/metaneutrons/devserial/issues/158)) ([2de0d81](https://github.com/metaneutrons/devserial/commit/2de0d812dcb3e24f5946ffb1e49a3da8f6b440d5))
* **ipc:** say that a socket path is too long, and how to choose another one ([#155](https://github.com/metaneutrons/devserial/issues/155)) ([07380f1](https://github.com/metaneutrons/devserial/commit/07380f1f3127a3cf5b5ed2b3488943faf1cedd7d))

## [0.2.15](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.14...devserial-v0.2.15) (2026-10-15)


### Bug Fixes

* **tui:** show a control line as unknown after a macro, as the window does ([#152](https://github.com/metaneutrons/devserial/issues/152)) ([d01fe84](https://github.com/metaneutrons/devserial/commit/d01fe8419f862d5fe3d5babeebef436ff568f193))

## [0.2.14](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.13...devserial-v0.2.14) (2026-10-15)


### Features

* **daemon:** delete the lines above or below one line, with a copy first ([#147](https://github.com/metaneutrons/devserial/issues/147)) ([67dd8c1](https://github.com/metaneutrons/devserial/commit/67dd8c16d5d0203eabaf11deea3af550ccf174d7))
* **gui:** ask before the stored capture is cleared, in the window and the terminal ([#146](https://github.com/metaneutrons/devserial/issues/146)) ([50db1ef](https://github.com/metaneutrons/devserial/commit/50db1ef101ed1bcda5c06983c0fab1a3f5205e4f))
* **gui:** Cmd+F puts the cursor in the filter field ([#144](https://github.com/metaneutrons/devserial/issues/144)) ([7b2d975](https://github.com/metaneutrons/devserial/commit/7b2d9754e0017dbf345e32520a253d89bdc28384))
* **gui:** delete the lines above or below a line from its context menu ([#148](https://github.com/metaneutrons/devserial/issues/148)) ([0c9de53](https://github.com/metaneutrons/devserial/commit/0c9de532648bb4302c12d0f5f1af1b7e7be2cbba))


### Bug Fixes

* **gui:** centre the DTR and RTS indicators on their buttons ([#143](https://github.com/metaneutrons/devserial/issues/143)) ([392d6c1](https://github.com/metaneutrons/devserial/commit/392d6c18456f90349f788b62934e979795dc19e0))

## [0.2.13](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.12...devserial-v0.2.13) (2026-10-15)


### Features

* **esp:** flash with the espflash library instead of the tool ([#141](https://github.com/metaneutrons/devserial/issues/141)) ([3f4783b](https://github.com/metaneutrons/devserial/commit/3f4783b053f4f33fb6915bccd8392537d42ac393))


### Bug Fixes

* **daemon:** do not warn about a daemon of the same build without git ([#138](https://github.com/metaneutrons/devserial/issues/138)) ([696e57f](https://github.com/metaneutrons/devserial/commit/696e57fb362c71b243946f28c895a15d2642348e))
* **gui:** show DTR and RTS as buttons with a state indicator ([#142](https://github.com/metaneutrons/devserial/issues/142)) ([e6ababd](https://github.com/metaneutrons/devserial/commit/e6ababd355dade29fb7f77fc1ad5d141bd20b0a1))

## [0.2.12](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.11...devserial-v0.2.12) (2026-10-13)


### Bug Fixes

* **esp:** find espflash outside the shell's PATH and say why it is missing ([#135](https://github.com/metaneutrons/devserial/issues/135)) ([09e184c](https://github.com/metaneutrons/devserial/commit/09e184c9ed97b3d84616cc010918070122eea60b))
* **gui:** set the timestamp in the monospaced font ([#136](https://github.com/metaneutrons/devserial/issues/136)) ([e745f8b](https://github.com/metaneutrons/devserial/commit/e745f8b3a820b9279eda4a83ff7f5327c8a63603))

## [0.2.11](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.10...devserial-v0.2.11) (2026-10-12)


### Features

* **daemon:** warn when the daemon is another build ([#133](https://github.com/metaneutrons/devserial/issues/133)) ([4510dd0](https://github.com/metaneutrons/devserial/commit/4510dd0b2e1597032a9c53dfa7cd88c1adb3e058))

## [0.2.10](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.9...devserial-v0.2.10) (2026-10-12)


### Features

* address and token for the REST interface in the window and the TUI ([#111](https://github.com/metaneutrons/devserial/issues/111)) ([391f383](https://github.com/metaneutrons/devserial/commit/391f383aded1b3fadac27f2c8dc0b0f81eefccc1))
* **skill:** ship an agent skill and keep it current ([#125](https://github.com/metaneutrons/devserial/issues/125)) ([3295535](https://github.com/metaneutrons/devserial/commit/32955355f2848a91793de155b51f0bc60c395531))


### Bug Fixes

* **gui:** name no interfaces in the window's subtitle ([#126](https://github.com/metaneutrons/devserial/issues/126)) ([5087797](https://github.com/metaneutrons/devserial/commit/5087797197263ec732fe0c40ea257aec3e2c4287))

## [0.2.9](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.8...devserial-v0.2.9) (2026-10-11)


### Bug Fixes

* **daemon:** lose no request when the daemon stops ([#122](https://github.com/metaneutrons/devserial/issues/122)) ([b57f6e3](https://github.com/metaneutrons/devserial/commit/b57f6e364d69582d3ff416b63596875a58a68809)), closes [#114](https://github.com/metaneutrons/devserial/issues/114)

## [0.2.8](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.7...devserial-v0.2.8) (2026-10-11)


### Features

* **daemon:** ask on quit, and set the idle period from the monitors ([#119](https://github.com/metaneutrons/devserial/issues/119)) ([b8df9af](https://github.com/metaneutrons/devserial/commit/b8df9af8983556d55e70dcc1a131957c11566409))
* **daemon:** long-lived clients hold a lease ([#118](https://github.com/metaneutrons/devserial/issues/118)) ([0457a28](https://github.com/metaneutrons/devserial/commit/0457a283cda180c6daa79553de151272dcabbaf1))
* **daemon:** stop by itself once idle ([#117](https://github.com/metaneutrons/devserial/issues/117)) ([1ac5f46](https://github.com/metaneutrons/devserial/commit/1ac5f46558eaa0de2007965d7f75f5cf8d6a1722))


### Bug Fixes

* **gui:** ask about the daemon on Cmd+Q and Quit from the Dock ([#120](https://github.com/metaneutrons/devserial/issues/120)) ([914ed10](https://github.com/metaneutrons/devserial/commit/914ed101cf93a38835e8067ab1ca69111560345b)), closes [#114](https://github.com/metaneutrons/devserial/issues/114)
* **gui:** wire the window that `devserial monitor` opens ([#112](https://github.com/metaneutrons/devserial/issues/112)) ([b2bebcc](https://github.com/metaneutrons/devserial/commit/b2bebcc55743099a8afba300c3dd8a689a8f9ad7))

## [0.2.7](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.6...devserial-v0.2.7) (2026-09-30)


### Bug Fixes

* identify Sparkle public readback requests ([0d92675](https://github.com/metaneutrons/devserial/commit/0d92675ce7e7dbe796a46650272f9b00d0abcddf))

## [0.2.6](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.5...devserial-v0.2.6) (2026-09-29)


### Bug Fixes

* **release:** correct Homebrew cask stanza order ([bb200b4](https://github.com/metaneutrons/devserial/commit/bb200b4b67f919f98297360f2d001f672d252282))

## [0.2.5](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.4...devserial-v0.2.5) (2026-09-29)


### Features

* **macos:** add signed Sparkle app updates ([20a4568](https://github.com/metaneutrons/devserial/commit/20a4568a597bf7e085a2406a72593b36943f284a))


### Bug Fixes

* **release:** dispatch and verify APT archive import ([2f8765e](https://github.com/metaneutrons/devserial/commit/2f8765ee82a0b89de09e3224c07259dcce8fcf4c))

## [0.2.4](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.3...devserial-v0.2.4) (2026-09-29)


### Bug Fixes

* **packaging:** use supported macOS cask dependency ([#98](https://github.com/metaneutrons/devserial/issues/98)) ([1a3857b](https://github.com/metaneutrons/devserial/commit/1a3857b10c88ae082787b80b84707a4a38312ce0))

## [0.2.3](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.2...devserial-v0.2.3) (2026-09-29)


### Features

* **display:** add semantic capture colors ([d497fe6](https://github.com/metaneutrons/devserial/commit/d497fe62d85399470b9c5d6e5166c7d0573e182a))


### Bug Fixes

* **gui:** add native macOS color menu toggle ([#93](https://github.com/metaneutrons/devserial/issues/93)) ([2424260](https://github.com/metaneutrons/devserial/commit/2424260c2a51d18867f1b22bfa40bd125b556888))
* harden REST and MCP interfaces ([#95](https://github.com/metaneutrons/devserial/issues/95)) ([c4e6a28](https://github.com/metaneutrons/devserial/commit/c4e6a28560c38631def66b104b0987e832eaadcc))
* make repeated REST enable idempotent ([#97](https://github.com/metaneutrons/devserial/issues/97)) ([a25b8f3](https://github.com/metaneutrons/devserial/commit/a25b8f36f2ca15fcafc0891c4138255b9d55d88b))

## [0.2.2](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.1...devserial-v0.2.2) (2026-09-28)


### Bug Fixes

* **monitor:** make REST controls accurate and responsive ([b997910](https://github.com/metaneutrons/devserial/commit/b997910b112d4a1e9aeefdd2067c0e0edcd6f3bf))
* **monitor:** one marker per event ([06840de](https://github.com/metaneutrons/devserial/commit/06840de7ef8fce54a1c3557a6eeff823ae4216c3))

## [0.2.1](https://github.com/metaneutrons/devserial/compare/devserial-v0.2.0...devserial-v0.2.1) (2026-09-11)


### Bug Fixes

* **packaging:** a description Homebrew accepts ([#80](https://github.com/metaneutrons/devserial/issues/80)) ([b8de828](https://github.com/metaneutrons/devserial/commit/b8de828b31dfa05826d2348a8b7fa1d89ae10f06))

## [0.2.0](https://github.com/metaneutrons/devserial/compare/devserial-v0.1.14...devserial-v0.2.0) (2026-09-11)


### ⚠ BREAKING CHANGES

* the csv and jsonl exports change. The line id column is named id rather than line, timestamp carries nine fractional digits rather than three, and timestamp_ns is a string rather than a number.

### Features

* every monitor attaches to the daemon ([#69](https://github.com/metaneutrons/devserial/issues/69)) ([62b298a](https://github.com/metaneutrons/devserial/commit/62b298a08f2ae16cbe85f6661bb41ae6d0731e64))
* one timestamp story ([#73](https://github.com/metaneutrons/devserial/issues/73)) ([6e8ec80](https://github.com/metaneutrons/devserial/commit/6e8ec806dfe9133de2b02c966c612d45a4e83f44))
* **rest:** driving the device, and the specification ([#79](https://github.com/metaneutrons/devserial/issues/79)) ([2fb7b61](https://github.com/metaneutrons/devserial/commit/2fb7b611aa8f348f66c30c9b9c1608e1af240a6e))
* **rest:** reading over HTTP ([#75](https://github.com/metaneutrons/devserial/issues/75)) ([a21bbb5](https://github.com/metaneutrons/devserial/commit/a21bbb52df4ec7c1b2dc25f98eb2befd4259524b))
* **rest:** streaming the capture over SSE ([#78](https://github.com/metaneutrons/devserial/issues/78)) ([9842ba4](https://github.com/metaneutrons/devserial/commit/9842ba4773c286ee661dbce627f66adaae7ffe3b))
* **rest:** the server and its switch ([#74](https://github.com/metaneutrons/devserial/issues/74)) ([efd9af7](https://github.com/metaneutrons/devserial/commit/efd9af7c25229bd80f33535086cd6e897f9a5c90))

## [0.1.14](https://github.com/metaneutrons/devserial/compare/devserial-v0.1.13...devserial-v0.1.14) (2026-09-06)


### Features

* **gui:** scale the interface, from the View menu, the status bar or the keyboard ([#54](https://github.com/metaneutrons/devserial/issues/54)) ([40bb832](https://github.com/metaneutrons/devserial/commit/40bb8326fa98d0c6c79694d1578acda921a46685))


### Bug Fixes

* **gui:** the opening screen and the connect dialog are one view again ([#54](https://github.com/metaneutrons/devserial/issues/54)) ([40bb832](https://github.com/metaneutrons/devserial/commit/40bb8326fa98d0c6c79694d1578acda921a46685)). Added by hand: the same commit carries this, and its subject names it, but a `feat` subject files the whole of it under Features

## [0.1.13](https://github.com/metaneutrons/devserial/compare/devserial-v0.1.12...devserial-v0.1.13) (2026-09-06)


### Features

* **tui:** protocol choice, export and firmware flashing ([#50](https://github.com/metaneutrons/devserial/issues/50)) ([32bbf1c](https://github.com/metaneutrons/devserial/commit/32bbf1cf4214daa3b0e94f3d32a57fdde7421dd3))


### Bug Fixes

* **release:** no test scaffolding in the shipped binary ([#51](https://github.com/metaneutrons/devserial/issues/51)) ([f5b0af3](https://github.com/metaneutrons/devserial/commit/f5b0af3c8028d4e21d2279a396c08f2e9bd24f38))

## [0.1.12](https://github.com/metaneutrons/devserial/compare/devserial-v0.1.11...devserial-v0.1.12) (2026-09-06)


### Features

* **esp:** the tool output line by line while it runs ([#45](https://github.com/metaneutrons/devserial/issues/45)) ([3acfd69](https://github.com/metaneutrons/devserial/commit/3acfd69c02e48655f47324310ee8dcd3990dfe68))
* **macos:** a notarized app bundle beside the CLI ([#42](https://github.com/metaneutrons/devserial/issues/42)) ([8f9cc2a](https://github.com/metaneutrons/devserial/commit/8f9cc2a1ed1e8b8dd81083d174b1135b6503286b))
* **tui:** clear the view, filter, control lines and macros ([#48](https://github.com/metaneutrons/devserial/issues/48)) ([c4915d9](https://github.com/metaneutrons/devserial/commit/c4915d9e14849dad3327d283bae2a376e47e4ff2))
* **tui:** input history, line ending and releasing the port ([#49](https://github.com/metaneutrons/devserial/issues/49)) ([102deee](https://github.com/metaneutrons/devserial/commit/102deee57b0d5829c2f19737b78311d61b5e00e7))
* **gui:** flash firmware from the monitor window ([a3966ac](https://github.com/metaneutrons/devserial/commit/a3966ace55bbe3668200905a52e2639ec961de25)). Added by hand: the change travelled in the commit for [#47](https://github.com/metaneutrons/devserial/issues/47), whose subject does not name it, and would otherwise have stayed invisible


### Bug Fixes

* the surfaces notice and show when the device disappears ([#47](https://github.com/metaneutrons/devserial/issues/47)) ([a3966ac](https://github.com/metaneutrons/devserial/commit/a3966ace55bbe3668200905a52e2639ec961de25))
* **gui:** the connection screen gets its layout in order ([#44](https://github.com/metaneutrons/devserial/issues/44)) ([7706c00](https://github.com/metaneutrons/devserial/commit/7706c00aeae7aae4fd58a786c59e09e35581dcad))

## [0.1.11](https://github.com/metaneutrons/devserial/compare/devserial-v0.1.10...devserial-v0.1.11) (2026-09-05)


### Bug Fixes

* **ci:** give the AUR index twenty minutes instead of five ([#40](https://github.com/metaneutrons/devserial/issues/40)) ([4dd7b4d](https://github.com/metaneutrons/devserial/commit/4dd7b4d2da20dc84a418cdce665aa1a70643ea2a))

## [0.1.10](https://github.com/metaneutrons/devserial/compare/devserial-v0.1.9...devserial-v0.1.10) (2026-09-05)


### Bug Fixes

* **ci:** the formula read-back compares byte by byte ([#38](https://github.com/metaneutrons/devserial/issues/38)) ([7418ab6](https://github.com/metaneutrons/devserial/commit/7418ab6f693348f02c48a8a048f217132cf6a1bc))

## [0.1.9](https://github.com/metaneutrons/devserial/compare/devserial-v0.1.8...devserial-v0.1.9) (2026-09-05)


### Bug Fixes

* **ci:** wait for the tap's first check to exist before waiting on it ([#36](https://github.com/metaneutrons/devserial/issues/36)) ([050859a](https://github.com/metaneutrons/devserial/commit/050859a87b77fb0380504d086251e2ae709be1f3))

## [0.1.8](https://github.com/metaneutrons/devserial/compare/devserial-v0.1.7...devserial-v0.1.8) (2026-09-05)


### Bug Fixes

* **ci:** the Homebrew step names repository and branch explicitly ([#34](https://github.com/metaneutrons/devserial/issues/34)) ([5d4dc50](https://github.com/metaneutrons/devserial/commit/5d4dc5076c942417c887e72747a32302255c3ee8))

## [0.1.7](https://github.com/metaneutrons/devserial/compare/devserial-v0.1.6...devserial-v0.1.7) (2026-09-05)


### Bug Fixes

* **ci:** no debug package from the AUR source package, and an unambiguous selection ([#32](https://github.com/metaneutrons/devserial/issues/32)) ([b43a93a](https://github.com/metaneutrons/devserial/commit/b43a93a4da482576d3661a4afade3e3f7cd02544))

## [0.1.6](https://github.com/metaneutrons/devserial/compare/devserial-v0.1.5...devserial-v0.1.6) (2026-09-05)


### Bug Fixes

* **ci:** the AUR preflight rejected a valid credential ([#30](https://github.com/metaneutrons/devserial/issues/30)) ([ee29580](https://github.com/metaneutrons/devserial/commit/ee295801cc2b2f6c2eec5873aaecbab180376a2c))

## [0.1.5](https://github.com/metaneutrons/devserial/compare/devserial-v0.1.4...devserial-v0.1.5) (2026-09-05)


### Features

* rework the architecture, apply the repository standard and harden the release ([#6](https://github.com/metaneutrons/devserial/issues/6)) ([578da88](https://github.com/metaneutrons/devserial/commit/578da88b9d81ebe023f7e49178e1b779d5768dbd))


### Bug Fixes

* **ci:** accept both spellings file uses for a statically linked binary ([#16](https://github.com/metaneutrons/devserial/issues/16)) ([fbeb134](https://github.com/metaneutrons/devserial/commit/fbeb134dea72fdd9b3ad65773d7a647271d2f0c8))
* **ci:** issue the app token through client-id instead of app-id ([#29](https://github.com/metaneutrons/devserial/issues/29)) ([4c969ea](https://github.com/metaneutrons/devserial/commit/4c969ea49b96a27077819d1aafeb667456a5eed1))
* **ci:** put the AUR licences under $pkgname and disable LTO for the source build ([#17](https://github.com/metaneutrons/devserial/issues/17)) ([38fa49e](https://github.com/metaneutrons/devserial/commit/38fa49e661528ef48f90f5384234a71fc0b841b3))
* **ci:** read the release state back without the field that does not exist ([#18](https://github.com/metaneutrons/devserial/issues/18)) ([bbea268](https://github.com/metaneutrons/devserial/commit/bbea268e84e20d178533e039b99099421c7fb96e))

## [0.1.4](https://github.com/metaneutrons/devserial-mcp/compare/devserial-v0.1.3...devserial-v0.1.4) (2026-08-23)


### Bug Fixes

* **ci:** disable monitor feature for aarch64-linux targets in release workflow ([c1ab527](https://github.com/metaneutrons/devserial-mcp/commit/c1ab5274efc091685eb4d9f3765fccae2f16f26f))
* **ci:** disable monitor feature for musl targets in release workflow ([bf19f9d](https://github.com/metaneutrons/devserial-mcp/commit/bf19f9da4669a43ce0243e6b794018a54a8d3009))
* **ci:** use full release tag in homebrew formula download URL ([3d2aae0](https://github.com/metaneutrons/devserial-mcp/commit/3d2aae0adb55d3fcb4d03d9b5816b22f6b5ed86e))
* **gui:** enable x11 and wayland features for eframe on Linux ([d3e8851](https://github.com/metaneutrons/devserial-mcp/commit/d3e885140fb317b14ca27934724cd7f0eb1d2f61))
* **ipc:** support non-unix targets and gate daemon lifecycle tests ([8936247](https://github.com/metaneutrons/devserial-mcp/commit/8936247a4011afa92ca0a506e88f50909e6c9365))

## [0.1.3](https://github.com/metaneutrons/devserial-mcp/compare/devserial-v0.1.2...devserial-v0.1.3) (2026-08-23)


### Features

* add background daemon, modular CLI, serial BREAK, and X/Y/ZMODEM protocols ([#3](https://github.com/metaneutrons/devserial-mcp/issues/3)) ([010f7a2](https://github.com/metaneutrons/devserial-mcp/commit/010f7a272800cec71d8401396cfc5c859532c378))

## [0.1.2](https://github.com/metaneutrons/devserial-mcp/compare/devserial-v0.1.1...devserial-v0.1.2) (2026-05-25)


### Bug Fixes

* **ci:** disable monitor feature for Linux ARM64 cross-compile ([0f957f4](https://github.com/metaneutrons/devserial-mcp/commit/0f957f44a01aed9f22d79453c9d2560315fa7a0b))
* **ci:** use native ARM64 runners instead of cross-compile ([518a899](https://github.com/metaneutrons/devserial-mcp/commit/518a8990d5904653a4d8d360924721aedcd70bcf))

## [0.1.1](https://github.com/metaneutrons/devserial-mcp/compare/devserial-v0.1.0...devserial-v0.1.1) (2026-05-25)


### Features

* **cli:** show help when run interactively, MCP only via pipe ([9cec90a](https://github.com/metaneutrons/devserial-mcp/commit/9cec90a169db895e18dcbd36f7b4be842a8933dd))
* initial release ([b76b5c5](https://github.com/metaneutrons/devserial-mcp/commit/b76b5c5b8c098d6019f6dfb9e48862a800ef82a2))
