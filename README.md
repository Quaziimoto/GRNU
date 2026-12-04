![GRNU](GRNU.svg?v=2)

## DISCLAIMER: Not affiliated with Rust or GNU in any way

# GRNU
GNU Rust, Not Unix, a rewrite of GNU software in rust .

You might be saying "Isn't this just uutils?" and you would be right, except for this was made as a way for myself to learn 1. Rust 2. OS system development, so I don't really care (also I plan on adding more than just coreutils).
All coreutil commands will be the same as their GNU coreutil commands except with 'r' added to the beginning, for example, 'rls' instead of 'ls'.

It is also *very* new, so expect bugs everywhere.

## GRNUpkg Installation
GRNUpkg is GRNU's package manager. It uses a stripped down backend of apt, dnf, and arch user repository to use those in one place.

1. Install Rust if you don't have it: https://rustup.rs
2. After cloning the repo, go into the directory and run the install script.

```bash
   cd GRNU/grnupkg
   chmod +x install.sh
   ./install.sh
```
3. Then, copy what it asks you to in either .bashrc or .zshrc, which ever you have (fish_add_path ~/.cargo/bin for fish)
```bash
   echo 'export PATH="$HOME/.cargo/bin:$PATH"' >> ~/.bashrc
   source ~/.bashrc
```
4. There is a bug that requires you to run the second command everytime on startup, but I'll try to fix that soon.
## rutils Installation
GRNU currently runs on Linux and other Unix-like systems only.
You can develop it using Windows (assuming you are using the activation scripts), though I have not tested installing it.

1. Install Rust if you don't have it: https://rustup.rs
2. If you have rustup's old `rls` (the retired Rust Language Server) in `~/.cargo/bin`, remove it, since it uses the same name:

   ```bash
   rm -f ~/.cargo/bin/rls
   ```
   
3. Install every rutils command at once:
   ```bash
   cargo install --git https://github.com/KermitTheMagnificant/GRNU.git rutils
   ```

To update to the latest version, run the same `cargo install` command again.

## Current Features 

### rls 
- current tags: -a, -l
- DESC: Lists files in a directory (the current one by default).
### rpwd
- current tags: none
- DESC: Prints Working Directory.
### rcd
- current tags: none
- DESC: Changes current directory. In order to run in testing, you have to run either activate.ps1 or activate.sh (assuming it already isn't in your bash/zsh/fish folder)
### rcat
- current tags: none
- DESC: Prints the contents of a given file.
### rmkdir
- current tags: none
- DESC: Creates a new directory
## Planned Future Features
### Immediate Planned Changes
1. chmod/chown/chroot
2. cp
3. dd
4. mv
5. yes
6. kill
7. whoami
8. rm
### Ambitious Planned Changes
(I wouldn't count on getting to this point, assuming this stays a personal project.)
1. nano
2. bash
3. GRUB
