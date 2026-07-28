# niri-side-panel

Um drawer para o niri que usa janelas reais de aplicativos. O painel não é uma
layer-shell sobreposta: a janela do TickTick ou Obsidian entra como uma coluna
tiled à direita (ou à esquerda), e a janela que já estava em uso ocupa o espaço
restante.

Ao fechar o painel, a aplicação é movida para o workspace nomeado
`__sidepanel`, e a largura anterior da janela principal é restaurada. Clicar em
outra janela, no desktop ou mudar de workspace também fecha o painel quando
`auto_hide` está habilitado.

## Como funciona

O niri não possui uma API de plugins dentro do compositor. Por isso, este
projeto é um daemon externo que usa diretamente o socket IPC JSON do niri:

1. acompanha workspaces, janelas e foco pelo `event-stream`;
2. localiza a janela pelo `app_id`;
3. inicia o Flatpak quando a aplicação ainda não está aberta;
4. move a janela do workspace de estacionamento para o workspace focado;
5. transforma-a em tiled, posiciona a coluna e ajusta as larguras;
6. quando o foco sai, estaciona a janela novamente.

O daemon nunca encerra TickTick ou Obsidian. As aplicações continuam abertas no
workspace de estacionamento, então as próximas aberturas são imediatas.

## Requisitos

- niri 26.04 (o projeto fixa `niri-ipc = 26.4.0`);
- Rust 1.88 ou mais recente;
- Flatpak;
- TickTick `com.ticktick.TickTick`;
- Obsidian `md.obsidian.Obsidian`;
- DMS 1.5 ou mais recente, somente para o widget opcional.

Confira os Flatpaks:

```sh
flatpak info com.ticktick.TickTick
flatpak info md.obsidian.Obsidian
```

## Instalação

O instalador compila o binário, cria a configuração inicial sem sobrescrever
uma existente, instala o plugin local do DMS e habilita/inicia o serviço
systemd do usuário:

```sh
./scripts/install.sh
```

Ele instala:

- binário em `~/.local/bin/niri-side-panel`;
- configuração em `~/.config/niri-side-panel/config.toml`;
- plugin em `~/.config/DankMaterialShell/plugins/niriSidePanel`;
- unit file em `~/.config/systemd/user/niri-side-panel.service`.

Para apenas instalar o serviço sem habilitá-lo:

```sh
./scripts/install.sh --no-enable-service
```

Os atalhos e o widget DMS usam o caminho absoluto do executável e não dependem
de `~/.local/bin` estar no `PATH` da sessão gráfica.

### Configuração obrigatória do niri

Mescle [integrations/niri/config.kdl](integrations/niri/config.kdl) no seu
`~/.config/niri/config.kdl`. O trecho cria o workspace de estacionamento,
regras para as duas janelas Flatpak e adiciona estes atalhos:

| Atalho | Ação |
|---|---|
| `Mod+Ctrl+T` | alternar TickTick |
| `Mod+Ctrl+O` | alternar Obsidian |
| `Mod+Ctrl+Escape` | fechar qualquer painel |

Valide e recarregue:

```sh
niri validate
niri msg action load-config-file
```

Confira o serviço iniciado pelo instalador:

```sh
systemctl --user status niri-side-panel.service
niri-side-panel --json status
```

Em uma atualização, o instalador encerra uma instância antiga do daemon antes
de iniciar a nova versão pelo systemd.

Ao atualizar da versão `0.1.0`, remova estas entradas antigas do niri:

- `spawn-at-startup "niri-side-panel" "daemon"`;
- atalhos que executem apenas `"niri-side-panel"` sem caminho absoluto;
- `Mod+Shift+T`, que entra em conflito com os binds gerados pelo DMS.

Em seguida, mescle novamente o arquivo KDL atual, que usa `Mod+Ctrl` e resolve o
executável por `$HOME/.local/bin`.

### Integração com Dank Material Shell

Depois de executar o instalador:

```sh
dms restart
```

Abra as configurações do DMS, habilite **Niri Side Panels** e adicione o widget
à DankBar. O popout oferece botões para TickTick e Obsidian.

As configurações do plugin no DMS controlam:

- largura independente para TickTick e Obsidian;
- lado esquerdo ou direito;
- auto-hide;
- rótulo exibido na DankBar;
- caminho do executável.

Esses valores sobrescrevem o TOML somente quando o painel é aberto pelo DMS.
Os atalhos do niri continuam usando
[config/config.toml](config/config.toml).

## Uso da CLI

```sh
niri-side-panel toggle ticktick
niri-side-panel toggle obsidian
niri-side-panel hide
niri-side-panel status
niri-side-panel --json status
niri-side-panel reload
```

Também é possível sobrescrever propriedades por chamada:

```sh
niri-side-panel toggle obsidian \
  --width 0.45 \
  --side left \
  --auto-hide false
```

Para depurar, execute o daemon em um terminal:

```sh
RUST_LOG=niri_side_panel=debug niri-side-panel daemon
```

## Desinstalação

O desinstalador encerra o daemon, desabilita o serviço systemd e remove o
binário, o unit file e o plugin DMS:

```sh
./scripts/uninstall.sh
```

Por padrão, `~/.config/niri-side-panel` é preservado. Para remover também a
configuração:

```sh
./scripts/uninstall.sh --purge
```

As entradas do `config.kdl` do niri não são alteradas automaticamente. Remova o
workspace `__sidepanel`, as regras de janela e os três atalhos; depois execute:

```sh
niri validate
niri msg action load-config-file
dms restart
```

## Configuração

A configuração inicial já aponta para os IDs Flatpak corretos:

```toml
[general]
stash_workspace = "__sidepanel"
auto_hide_delay_ms = 180
hide_on_null_focus = true
hide_on_workspace_change = true

[panels.ticktick]
flatpak_id = "com.ticktick.TickTick"
app_id = "(?i)^(ticktick|com\\.ticktick\\.TickTick)$"
width = 0.34
side = "right"
auto_hide = true

[panels.obsidian]
flatpak_id = "md.obsidian.Obsidian"
app_id = "(?i)^(obsidian|md\\.obsidian\\.Obsidian)$"
width = 0.40
side = "right"
auto_hide = true
```

Depois de editar o arquivo instalado, rode:

```sh
niri-side-panel reload
```

## Limitações conhecidas

- `__sidepanel` é um workspace nomeado normal e aparece no overview do niri. O
  niri ainda não expõe um workspace scratchpad oculto. O daemon impede que ele
  permaneça ativo e move janelas não configuradas para um workspace normal.
- O matcher escolhe a janela mais recentemente usada quando uma aplicação
  possui várias janelas com o mesmo `app_id`.
- Uma atualização futura do protocolo IPC do niri pode exigir atualizar a
  versão fixada da crate `niri-ipc`.
