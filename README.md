# niri-side-panel

Um drawer para o niri que usa janelas reais de aplicativos. A janela do
TickTick, Obsidian, Readest ou Discord aparece como um painel floating ancorado
à direita ou à esquerda do workspace atual, sem redimensionar as janelas tiled.

Ao fechar o painel, a aplicação permanece no último workspace, mas vira a
última coluna tiled à direita, sem foco. O estado aberto/fechado é independente
por output: clicar em uma janela de outra tela não fecha o painel. Clicar em
outra janela na mesma tela, no desktop daquela tela ou mudar seu workspace fecha
imediatamente o painel, a menos que sua aplicação esteja fixada.

Os estados fixado e expandido pertencem à aplicação, não ao output. Eles
acompanham sua janela quando ela é movida para outra tela, sobrevivem enquanto a
aplicação permanece aberta e não são gravados na configuração.

O modo dock mantém a aplicação floating à direita com 30% como largura mínima.
Se a aplicação exigir mais espaço, o daemon usa a largura efetiva informada pelo
niri e distribui o restante proporcionalmente entre as colunas tiled que já
estavam visíveis. A largura pode ser ajustada até 50% pelo menu do DMS. Ele
acompanha o workspace ativo do output em que foi habilitado, restaurando as
larguras do workspace anterior antes de sair. Trocar o foco para outro output
não move o dock entre telas.

## Como funciona

O niri não possui uma API de plugins dentro do compositor. Por isso, este
projeto é um daemon externo que usa diretamente o socket IPC JSON do niri:

1. acompanha workspaces, janelas e foco pelo `event-stream`;
2. localiza a janela pelo `app_id`;
3. inicia o Flatpak quando a aplicação ainda não está aberta;
4. move a janela para o workspace ativo do output solicitado;
5. transforma-a em floating, aplica largura e altura e a ancora na borda;
6. ao fechar, transforma o painel na última coluna tiled à direita e restaura
   imediatamente o foco anterior, sem deixar a viewport no painel.

Depois que uma janela é escolhida como painel principal, o daemon preserva sua
identidade. Outras janelas abertas pelo mesmo aplicativo, como configurações e
pop-outs, permanecem independentes: elas abrem como floating com 60% × 70%, são
centralizadas e recebem foco normalmente, sem serem transformadas em painéis ou
estacionadas.

Quando o modo dock está habilitado, o passo 5 mantém o painel floating com pelo
menos 30% e redimensiona o conjunto tiled visível para ocupar o espaço restante.
Duas janelas lado a lado preservam sua proporção dentro desse espaço. Ao trocar
de workspace, o daemon restaura todas as larguras anteriores, move o painel com
`focus=false`, preserva sua geometria pronta e aplica o mesmo arranjo ao novo
workspace. Ao navegar
horizontalmente, ele ancora novamente as colunas na borda esquerda da área
livre para que nenhuma delas role para baixo do painel. Trocas de foco entre
colunas que já cabem nessa área não reaplicam a geometria da dock. Na ativação,
a borda é ancorada antes do redimensionamento, sem uma largura intermediária de
100%. Eventos de foco acumulados são comparados com o estado atual do niri, para
que trocas rápidas sejam consolidadas na última janela escolhida.

O daemon não encerra as aplicações ao esconder seus painéis. Elas continuam
abertas no último workspace em que foram usadas, então as próximas aberturas são
imediatas. Nenhum workspace especial é criado ou reservado.

## Requisitos

- niri 26.04 (o projeto fixa `niri-ipc = 26.4.0`);
- Rust 1.88 ou mais recente;
- Flatpak;
- TickTick `com.ticktick.TickTick`;
- Obsidian `md.obsidian.Obsidian`;
- Readest `com.bilingify.readest`;
- Discord `com.discordapp.Discord`;
- DMS 1.5 ou mais recente, somente para o widget opcional.

Confira os Flatpaks:

```sh
flatpak info com.ticktick.TickTick
flatpak info md.obsidian.Obsidian
flatpak info com.bilingify.readest
flatpak info com.discordapp.Discord
```

## Instalação

O instalador compila o binário, cria a configuração inicial sem sobrescrever
uma existente, instala o plugin local do DMS, migra a integração do niri e
habilita/inicia o serviço systemd do usuário:

```sh
./scripts/install.sh
```

Ao atualizar uma instalação anterior, ele adiciona somente as seções ausentes
de Discord e Readest. Antes de cada migração, preserva respectivamente os
backups `config.toml.bak.pre-discord` e `config.toml.bak.pre-readest`.

Ele instala:

- binário em `~/.local/bin/niri-side-panel`;
- configuração em `~/.config/niri-side-panel/config.toml`;
- plugin em `~/.config/DankMaterialShell/plugins/niriSidePanel`;
- integração em `~/.config/niri/niri-side-panel.kdl`;
- unit file em `~/.config/systemd/user/niri-side-panel.service`.

Antes de alterar `config.kdl`, o instalador cria um backup, remove somente
entradas conhecidas das versões anteriores e valida o resultado com
`niri validate`. Se a validação falhar, o arquivo original é restaurado.

Para apenas instalar o serviço sem habilitá-lo:

```sh
./scripts/install.sh --no-enable-service
```

Para instalar o snippet KDL sem alterar o `config.kdl` principal:

```sh
./scripts/install.sh --no-configure-niri
```

Os atalhos e o widget DMS usam o caminho absoluto do executável e não dependem
de `~/.local/bin` estar no `PATH` da sessão gráfica.

### Atalhos do niri

O instalador inclui automaticamente
[integrations/niri/config.kdl](integrations/niri/config.kdl). O arquivo instala
as regras das janelas Flatpak e estes atalhos:

| Atalho | Ação |
|---|---|
| `Mod+Ctrl+E` | alternar TickTick |
| `Mod+Ctrl+D` | alternar Obsidian |
| `Mod+Ctrl+Q` | alternar Readest |
| `Mod+Ctrl+W` | alternar Discord |
| `Mod+Ctrl+Escape` | fechar qualquer painel |
| `Mod+Ctrl+A` | fixar/desfixar o painel ativo |
| `Mod+Ctrl+S` | expandir/restaurar o painel ativo |

Para validar e recarregar manualmente:

```sh
niri validate
niri msg action load-config-file
```

Confira o serviço iniciado pelo instalador:

```sh
systemctl --user status niri-side-panel.service
niri-side-panel --json status
```

Em uma atualização, o instalador encerra uma instância antiga do daemon, migra
os snippets legados e inicia a nova versão pelo systemd.

### Integração com Dank Material Shell

Depois de executar o instalador:

```sh
dms restart
```

Abra as configurações do DMS, habilite **Niri Side Panels** e adicione o widget
à DankBar. O popout oferece botões para TickTick, Obsidian, Readest e Discord.
Cada instância do widget usa o nome da sua própria tela e controla somente o
painel daquele output. Quando uma aplicação está aberta, o botão de energia ao
lado do item solicita que o niri feche sua janela sem precisar focá-la primeiro.
Quando há um painel ativo, ações no topo do popout permitem fixar a aplicação,
acoplá-la como painel floating adaptativo ou expandir sua largura temporariamente
para 95% da área útil. Enquanto estiver acoplado, um slider ajusta sua largura
do mínimo aceito pela aplicação (nunca menos de 30%) até 50%.
Menus e popouts interativos da DankBar podem receber o foco sem fechar um painel
aberto. Cliques no desktop ou em outra janela continuam respeitando as opções
de fechamento automático.

As configurações do plugin no DMS controlam:

- largura independente para TickTick, Obsidian, Readest e Discord;
- altura do painel;
- margem da borda;
- lado esquerdo ou direito;
- duração da animação de fechamento;
- rótulo exibido na DankBar;
- caminho do executável.

Esses valores sobrescrevem o TOML somente quando o painel é aberto pelo DMS.
Os atalhos do niri continuam usando
[config/config.toml](config/config.toml).

## Uso da CLI

```sh
niri-side-panel toggle ticktick
niri-side-panel toggle obsidian
niri-side-panel toggle readest
niri-side-panel toggle discord
niri-side-panel hide
niri-side-panel close obsidian
niri-side-panel pin obsidian toggle
niri-side-panel dock obsidian toggle
niri-side-panel dock-width obsidian 0.40
niri-side-panel maximize-column
niri-side-panel expand obsidian toggle
niri-side-panel pin-active toggle
niri-side-panel dock-active toggle
niri-side-panel expand-active toggle
niri-side-panel status
niri-side-panel --json status
niri-side-panel reload
```

Sem `--output`, os comandos usam a tela focada. Para controlar uma tela
específica — inclusive sem mover o foco até ela — use o nome informado pelo
niri:

```sh
niri msg outputs
niri-side-panel --output HDMI-A-1 toggle obsidian
niri-side-panel --output HDMI-A-1 hide
niri-side-panel --output HDMI-A-1 --json status
```

O status JSON mantém `active` para o output selecionado e também expõe
`active_by_output` com todos os painéis visíveis. Cada item de `panels` inclui
`fixed`, `docked`, `expanded`, `normal_width`, `dock_width`, `dock_min_width` e
`current_width`; esses valores pertencem à aplicação.

`pin`, `dock` e `expand` aceitam `toggle`, `on` ou `off`. As variantes
`pin-active`, `dock-active` e `expand-active` resolvem a aplicação associada ao
output selecionado, mas alteram o estado global daquela aplicação. `pin` mantém
o painel floating no workspace original. `dock` fixa o painel floating à direita
com largura mínima de 30%, respeita uma largura mínima maior imposta pelo app e o
leva ao workspace ativo daquele output. Expandir não usa fullscreen e fica
indisponível enquanto o dock estiver ligado. `dock-width` ajusta a largura entre
30% e 50%; quando o app exige mais que o valor solicitado, prevalece o mínimo
aprendido pelo daemon.

O atalho `Mod+F` usa `maximize-column`. Sem um painel dockado, o comando delega
ao `maximize-column` nativo do niri. Com o dock ativo, ele alterna diretamente
entre o layout dividido e uma única coluna usando todo o espaço restante, sem
expandir por um instante por baixo do painel.

Também é possível sobrescrever propriedades por chamada:

```sh
niri-side-panel toggle obsidian \
  --width 0.60 \
  --height 1.0 \
  --margin 4 \
  --side left \
  --close-animation-ms 260
```

Para depurar, execute o daemon em um terminal:

```sh
RUST_LOG=niri_side_panel=debug niri-side-panel daemon
```

## Desinstalação

O desinstalador encerra o daemon, desabilita o serviço systemd e remove o
binário, o unit file, o plugin DMS e a integração gerenciada do niri:

```sh
./scripts/uninstall.sh
```

Por padrão, `~/.config/niri-side-panel` é preservado. Para remover também a
configuração:

```sh
./scripts/uninstall.sh --purge
```

Para manter o snippet e o include do niri:

```sh
./scripts/uninstall.sh --keep-niri-integration
```

## Configuração

A configuração inicial já aponta para os IDs Flatpak corretos:

```toml
[general]
hide_on_null_focus = true
hide_on_workspace_change = true

[panels.ticktick]
flatpak_id = "com.ticktick.TickTick"
app_id = "(?i)^(ticktick|com\\.ticktick\\.TickTick)$"
width = 0.70
height = 1.0
margin = 4
side = "right"
close_animation_ms = 260

[panels.obsidian]
flatpak_id = "md.obsidian.Obsidian"
app_id = "(?i)^(obsidian|md\\.obsidian\\.Obsidian)$"
width = 0.70
height = 1.0
margin = 4
side = "right"
close_animation_ms = 260

[panels.readest]
flatpak_id = "com.bilingify.readest"
app_id = "(?i)^(readest|com\\.bilingify\\.readest)$"
width = 0.70
height = 1.0
margin = 4
side = "right"
close_animation_ms = 260

[panels.discord]
flatpak_id = "com.discordapp.Discord"
app_id = "(?i)^(discord|com\\.discordapp\\.Discord)$"
terminate_on_close = true
width = 0.70
height = 1.0
margin = 4
side = "right"
close_animation_ms = 260
```

Depois de editar o arquivo instalado, rode:

```sh
niri-side-panel reload
```

`close_animation_ms` define quanto tempo o painel usa para deslizar para fora
antes de ser estacionado. Use `0` para desabilitar a animação.

O fechamento por perda de foco é orientado diretamente pelos eventos do niri e
não possui atraso configurável. `auto_hide_delay_ms` e `auto_hide` de arquivos
antigos ainda são aceitos para permitir a atualização, mas são ignorados.

Fixar, acoplar ou expandir uma aplicação não altera este arquivo. Os estados
continuam ao esconder e reabrir sua janela, mas são descartados quando a
aplicação é encerrada ou o daemon reinicia.

`terminate_on_close = true` faz o botão de energia encerrar todas as instâncias
do Flatpak com `flatpak kill`. Essa opção vem habilitada para o Discord porque
fechar apenas sua janela mantém o processo ativo na bandeja.

## Limitações conhecidas

- Um painel fechado continua sendo uma janela tiled no último workspace em que
  foi usado. Por isso, ele aparece no overview e mantém esse workspace vivo
  quando for a única janela restante. Se um comando de foco alcançar essa
  coluna, o daemon devolve o foco a uma janela comum.
- O fechamento discreto depende de existir uma janela tiled comum no workspace.
  Quando o painel for a única janela disponível, o niri não possui uma área
  invisível onde seja possível mantê-lo aberto.
- Com `height = 1.0`, o daemon usa a altura da janela tiled ativa como
  referência. Assim, o painel respeita os mesmos gaps superiores e inferiores
  do workspace. Aplicações ainda podem impor um tamanho mínimo; o daemon usa a
  largura real informada pelo niri para preservar a margem e manter a janela
  inteira visível.
- Na primeira ativação, o matcher prioriza uma janela tiled; entre janelas
  floating, prefere a mais alta e depois a mais recentemente usada. A partir
  daí, o daemon mantém a identidade da janela principal e trata as demais com o
  mesmo `app_id` como janelas auxiliares.
- Painéis diferentes podem ficar abertos ao mesmo tempo em outputs diferentes.
  Uma mesma janela não pode existir simultaneamente em duas telas; chamar o
  mesmo painel em outro output move-o para a nova tela.
- O dock restaura em pixels as larguras de todas as colunas que redimensionou.
  Mudanças manuais feitas enquanto elas dividem o espaço restante são
  substituídas pelas larguras originais ao trocar de workspace ou desligar o
  dock.
- Uma atualização futura do protocolo IPC do niri pode exigir atualizar a
  versão fixada da crate `niri-ipc`.
