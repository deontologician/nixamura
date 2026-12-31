# Configuration extractor.
#
# Reads an evaluated NixOS configuration and returns the static facts the
# generator needs, as a plain attribute set that serializes to JSON
# (schema nixamura.closure/v2).
#
# Three rules keep this honest:
#
#  * All or nothing. Every setting is either carried into the image, covered
#    by an assumption the author has acknowledged in `nixamura.assume`, or an
#    evaluation error. There is no fallback and no silent drop. All problems
#    are collected and reported together.
#
#  * Source only. The package set must be evaluated with
#    `allowNonSource = false`, so nothing in the closure is a prebuilt binary.
#
#  * String context is the closure. Values under `services` and `links` keep
#    their Nix string context, so the store paths they mention become the
#    image's contents. Assumptions have their context discarded: they are
#    recorded in the manifest, but pull nothing into the image.
{
  lib,
  config,
  options,
  pkgs,
  # Return only the ids of the assumptions this configuration needs.
  idsOnly ? false,
}:
let
  inherit (lib)
    attrNames
    concatStringsSep
    elem
    filterAttrs
    hasPrefix
    mapAttrs
    optional
    optionalString
    optionals
    concatMap
    unique
    ;
  cfg = config.nixamura;
  strip = builtins.unsafeDiscardStringContext;
  stripDeep =
    v:
    if builtins.isString v then
      strip v
    else if builtins.isList v then
      map stripDeep v
    else if builtins.isAttrs v then
      mapAttrs (_: stripDeep) v
    else
      v;

  # What becomes of a serviceConfig key. Each key is looked up here once and
  # is carried into the image, covered by an assumption the author must
  # acknowledge (service/<name>/<class>), or read elsewhere; a key in no
  # class is an error. The first class that names a key has it.
  carriedKeys = [
    "ExecStart"
    "ExecStartPre"
    "Type"
    "NotifyAccess"
    "User"
    "Group"
    "SupplementaryGroups"
    "Restart"
    "RestartSec"
    "SuccessExitStatus"
    "RestartPreventExitStatus"
    "UMask"
    "WorkingDirectory"
    "Environment"
    "EnvironmentFile"
    "AmbientCapabilities"
    "CapabilityBoundingSet"
    "NoNewPrivileges"
    "ExecStartPost"
    "RemainAfterExit"
    "RuntimeDirectoryPreserve"
    "Nice"
    "OOMScoreAdjust"
    "LoadCredential"
    "SetCredential"
    "PIDFile"
    "PermissionsStartOnly"
    "BusName"
    "RootDirectory"
    "RootDirectoryStartOnly"
    "BindPaths"
    "BindReadOnlyPaths"
    "MountAPIVFS"
  ]
  ++
    concatMap
      (d: [
        "${d}Directory"
        "${d}DirectoryMode"
      ])
      [
        "Runtime"
        "State"
        "Cache"
        "Logs"
        "Configuration"
      ];
  keyClasses = [
    # Compiled into the residual init.
    {
      class = "carried";
      keys = carriedKeys;
      prefixes = [ "Limit" ];
    }
    # Sandboxing only restricts what a service may do; a service that stays
    # inside its sandbox behaves the same without it. Not enforced.
    {
      class = "sandboxing";
      keys = [
        "SystemCallFilter"
        "SystemCallArchitectures"
        "SystemCallErrorNumber"
        "LockPersonality"
        "MemoryDenyWriteExecute"
        "RemoveIPC"
        "ProcSubset"
        "ReadWritePaths"
        "ReadOnlyPaths"
        "InaccessiblePaths"
        "NoExecPaths"
        "ExecPaths"
        "KeyringMode"
      ];
      prefixes = [
        "Protect"
        "Private"
        "Restrict"
        "IPAddress"
        "Device"
      ];
    }
    # Meaningless when configuration cannot change after the build.
    {
      class = "reload";
      keys = [ "ExecReload" ];
      prefixes = [ ];
    }
    # Read where they apply: how the image stops the unit, where its output
    # goes (the system-wide `logging` assumption), its account, its socket.
    {
      class = "elsewhere";
      keys = [
        "KillSignal"
        "TimeoutStopSec"
        "StandardInput"
        "StandardOutput"
        "StandardError"
        "DynamicUser"
        # Only acts on descriptors a socket unit passes in.
        "NonBlocking"
      ];
      prefixes = [
        "Syslog"
        "LogLevel"
        "LogRateLimit"
      ];
    }
    # How systemd stops a service. The image stops one only when the whole
    # machine is asked to stop.
    {
      class = "stop";
      keys = [
        "TimeoutSec"
        "TimeoutStartSec"
        "FinalKillSignal"
        "SendSIGKILL"
        "SendSIGHUP"
        "WatchdogSec"
        "WatchdogSignal"
      ];
      prefixes = [
        "Kill"
        "ExecStop"
      ];
    }
    # cgroup limits are not applied.
    {
      class = "resource-control";
      keys = [
        "Slice"
        "Delegate"
        "OOMPolicy"
      ];
      prefixes = [
        "Memory"
        "CPU"
        "IO"
        "Tasks"
      ];
    }
  ];
  keyClass =
    k:
    (lib.findFirst (c: elem k c.keys || lib.any (prefix: hasPrefix prefix k) c.prefixes) {
      class = "unknown";
    } keyClasses).class;

  consoleLike = [
    "journal"
    "journal+console"
    "syslog"
    "kmsg"
    "console"
    "inherit"
    "tty"
  ];

  # Units reached by construction: the residual init mounts filesystems and
  # the kernel configures the network before any service starts, and nothing
  # shuts down. Wanting one of these pulls nothing else into the appliance.
  satisfiedUnits = [
    "basic.target"
    "local-fs.target"
    "local-fs-pre.target"
    "multi-user.target"
    "network.target"
    "network-pre.target"
    "network-online.target"
    "nss-lookup.target"
    "nss-user-lookup.target"
    "remote-fs.target"
    "remote-fs-pre.target"
    "shutdown.target"
    "sysinit.target"
    "system.slice"
    "systemd-journald.socket"
    "time-set.target"
    "time-sync.target"
    "-.mount"
  ];

  unitConfigKeys = [
    "Description"
    "Documentation"
    "After"
    "Before"
    "Wants"
    "Requires"
    "Conflicts"
    "PartOf"
    # Every path is on the root filesystem or one the residual init mounts.
    "RequiresMountsFor"
    "DefaultDependencies"
    # Checked when the unit is about to start, as systemd does.
    "ConditionPathExists"
    "ConditionPathIsDirectory"
    "ConditionFileNotEmpty"
  ];

  # NixOS adds these to every unit. They point into the general-purpose
  # system profile, which the image does not contain (locale-and-time-zone).
  profileEnv = [
    "LOCALE_ARCHIVE"
    "TZDIR"
  ];

  list = v: if builtins.isList v then v else [ v ];
  # A unit can come in two halves: a unit file shipped by a package listed in
  # systemd.packages, and the NixOS module's settings, which systemd reads as
  # a drop-in on top of it. Both are read here. The package's half is a file
  # in the store, so reading it builds the package during evaluation.
  #
  # Merging follows systemd: a setting that takes a list accumulates across
  # the two, and an empty assignment clears what came before; any other
  # setting takes the later value, which is the module's.
  accumulates =
    key:
    lib.hasPrefix "Exec" key
    || lib.hasSuffix "Directory" key
    || lib.hasSuffix "Paths" key
    || elem key [
      "Environment"
      "EnvironmentFile"
      "PassEnvironment"
      "UnsetEnvironment"
      "AmbientCapabilities"
      "CapabilityBoundingSet"
      "SupplementaryGroups"
      "SystemCallFilter"
      "SystemCallArchitectures"
      "RestrictAddressFamilies"
      "RestrictNamespaces"
      "LoadCredential"
      "SetCredential"
      "DeviceAllow"
      "IPAddressAllow"
      "IPAddressDeny"
      "SuccessExitStatus"
      "RestartPreventExitStatus"
      "RestartForceExitStatus"
      "After"
      "Before"
      "Wants"
      "Requires"
      "Requisite"
      "BindsTo"
      "PartOf"
      "Conflicts"
      "Documentation"
    ];
  # A unit file as { Section = { Key = [ values in order ]; }; }.
  parseUnitFile =
    text:
    let
      joined = builtins.replaceStrings [ "\\\n" ] [ " " ] text;
      lines = builtins.filter builtins.isString (builtins.split "\n" joined);
      step =
        acc: raw:
        let
          line = lib.trim raw;
          header = builtins.match "\\[([A-Za-z0-9-]+)]" line;
          kv = builtins.match "([A-Za-z0-9]+)[ \t]*=[ \t]*(.*)" line;
        in
        if line == "" || lib.hasPrefix "#" line || lib.hasPrefix ";" line then
          acc
        else if header != null then
          acc // { section = builtins.head header; }
        else if kv != null && acc.section != null then
          acc
          // {
            out = lib.recursiveUpdate acc.out {
              ${acc.section}.${builtins.elemAt kv 0} =
                (acc.out.${acc.section}.${builtins.elemAt kv 0} or [ ]) ++ [ (builtins.elemAt kv 1) ];
            };
          }
        else
          throw "nixamura: a packaged unit file has a line that is not understood: ${line}";
    in
    (builtins.foldl' step {
      section = null;
      out = { };
    } lines).out;
  # Looking inside a package means building it, at evaluation time. A bare
  # NixOS system already lists several large ones (systemd, lvm2, nix), so
  # the packages this configuration adds are searched first, and the bare
  # system's only for a listed service that the configuration itself gives
  # no command.
  packagedUnit =
    name:
    let
      barePackages = map toString bare.config.systemd.packages;
      isBare = pkg: elem (toString pkg) barePackages;
      filesIn =
        packages:
        builtins.filter builtins.pathExists (
          concatMap (pkg: [
            "${pkg}/etc/systemd/system/${name}.service"
            "${pkg}/lib/systemd/system/${name}.service"
          ]) packages
        );
      added = filesIn (builtins.filter (pkg: !(isBare pkg)) config.systemd.packages);
      complete = (config.systemd.services.${name}.serviceConfig or { }) ? ExecStart;
      # Only for a service the image is to run: other units are looked at
      # for ordering alone.
      listed = elem name config.nixamura.services;
      files =
        if added != [ ] || complete || !listed then
          added
        else
          filesIn (builtins.filter isBare config.systemd.packages);
    in
    if files == [ ] then
      { }
    else
      parseUnitFile (strip (builtins.readFile (builtins.head files)));
  # Values as the module system holds them: one value, or a list where
  # there are several.
  afterReset =
    values:
    lib.foldl' (acc: v: if v == "" then [ ] else acc ++ [ v ]) [ ] values;
  mergeSection =
    packaged: module:
    let
      keys = unique (attrNames packaged ++ attrNames module);
      one =
        key:
        let
          below = packaged.${key} or [ ];
          above = if module ? ${key} then list module.${key} else [ ];
          all =
            if accumulates key then
              afterReset (below ++ above)
            else if module ? ${key} then
              above
            else
              [ (lib.last below) ];
        in
        if module ? ${key} && !(accumulates key) then
          module.${key}
        else if builtins.length all == 1 then
          builtins.head all
        else
          all;
    in
    lib.genAttrs keys one;
  # A unit's lists of other units, by NixOS option and by systemd key.
  dependencyKeys = {
    after = "After";
    before = "Before";
    wants = "Wants";
    requires = "Requires";
  };
  words = values: concatMap (v: builtins.filter (w: w != "") (lib.splitString " " v)) values;
  withPackaged =
    name: u:
    let
      p = packagedUnit name;
      unit = p.Unit or { };
    in
    if p == { } then
      u
    else
      u
      // {
        serviceConfig = mergeSection (p.Service or { }) u.serviceConfig;
        unitConfig = mergeSection (removeAttrs unit (
          [
            "Description"
            "Documentation"
          ]
          ++ builtins.attrValues dependencyKeys
        )) u.unitConfig;
      }
      // mapAttrs (field: key: unique (words (unit.${key} or [ ]) ++ u.${field})) dependencyKeys;
  # A socket unit stands for the service it starts: the image starts that
  # service at boot with the sockets open (see `listen` below), so what
  # orders itself after the socket, or needs it, gets the service.
  socketService =
    u:
    let
      n = lib.removeSuffix ".socket" u;
    in
    if
      lib.hasSuffix ".socket" u
      && (config.systemd.sockets.${n}.enable or false)
      && (config.systemd.services.${n}.enable or false)
    then
      "${n}.service"
    else
      u;
  socketServices = u: u // mapAttrs (field: _: unique (map socketService u.${field})) dependencyKeys;
  svcs = lib.mapAttrs (n: u: socketServices (withPackaged n u)) (
    filterAttrs (_: u: u.enable) config.systemd.services
  );
  tgts = filterAttrs (_: u: u.enable) config.systemd.targets;
  isService = lib.hasSuffix ".service";
  isTarget = lib.hasSuffix ".target";
  base = u: lib.removeSuffix ".target" (lib.removeSuffix ".service" u);
  allUnits =
    lib.mapAttrs' (n: v: lib.nameValuePair "${n}.service" v) svcs
    // lib.mapAttrs' (n: v: lib.nameValuePair "${n}.target" v) tgts;

  # What starting a unit pulls in: its own Wants= and Requires=, and every
  # unit that declares itself wantedBy or requiredBy it.
  pulledBy =
    u:
    unique (
      (
        if allUnits ? ${u} then
          allUnits.${u}.wants ++ allUnits.${u}.requires ++ (allUnits.${u}.bindsTo or [ ])
        else
          [ ]
      )
      ++ attrNames (filterAttrs (_: o: elem u (o.wantedBy ++ o.requiredBy)) allUnits)
    );
  roots = map (n: "${n}.service") cfg.services;
  closureUnits = map (i: i.key) (
    builtins.genericClosure {
      startSet = map (key: { inherit key; }) roots;
      operator =
        i: map (key: { inherit key; }) (builtins.filter (u: !(elem u satisfiedUnits)) (pulledBy i.key));
    }
  );
  applianceUnits = builtins.filter (u: isService u && allUnits ? ${u}) closureUnits;
  applianceTargets = builtins.filter (u: isTarget u && allUnits ? ${u}) closureUnits;
  applianceNames = map base applianceUnits;

  # A pulled-in unit that does not exist. Wants= on a missing unit is a no-op
  # in systemd; anything stronger, or a unit kind not compiled, is a problem.
  missing = builtins.filter (u: !(allUnits ? ${u})) closureUnits;
  requiredSomewhere =
    u: builtins.any (o: allUnits ? ${o} && elem u allUnits.${o}.requires) closureUnits;
  closureProblems =
    map (u: "unit '${u}' is pulled in but is not a NixOS-defined service or target") (
      builtins.filter (u: !(isService u || isTarget u) || requiredSomewhere u || elem u roots) missing
    )
    ++ map (u: "'${u}' is wanted but not defined in this configuration; define it or drop the Wants=") (
      builtins.filter (
        u: (isService u || isTarget u) && !(requiredSomewhere u) && !(elem u roots)
      ) missing
    );

  # Services that must have started before a target counts as reached.
  targetMembers =
    t:
    builtins.filter isService (
      concatMap
        (
          x:
          if isTarget x.key then
            builtins.filter (u: elem u applianceUnits) (pulledBy x.key)
            ++ builtins.filter (u: elem x.key allUnits.${u}.before) applianceUnits
          else
            [ ]
        )
        (
          builtins.genericClosure {
            startSet = [ { key = t; } ];
            operator =
              i:
              map (key: { inherit key; }) (
                builtins.filter (u: isTarget u && elem u applianceTargets) (pulledBy i.key)
              );
          }
        )
    );

  # Users and groups without a static id get one here, deterministically:
  # system accounts count down from 999, others up from 1000, in name order,
  # skipping ids already taken.
  allocate =
    accounts: idOf: isSystem:
    let
      used = builtins.filter (i: i != null) (lib.mapAttrsToList (_: idOf) accounts);
      free =
        step: n: taken:
        if elem n taken then free step (n + step) taken else n;
      go =
        start: step: names: taken:
        (builtins.foldl'
          (
            acc: n:
            let
              id = free step acc.next acc.taken;
            in
            {
              ids = acc.ids // {
                ${n} = id;
              };
              taken = acc.taken ++ [ id ];
              next = id + step;
            }
          )
          {
            ids = { };
            inherit taken;
            next = start;
          }
          names
        );
      dynamic = attrNames (filterAttrs (_: a: idOf a == null) accounts);
      sys = go 999 (-1) (builtins.filter (n: isSystem accounts.${n}) dynamic) used;
      normal = go 1000 1 (builtins.filter (n: !(isSystem accounts.${n})) dynamic) sys.taken;
    in
    mapAttrs (_: idOf) (filterAttrs (_: a: idOf a != null) accounts) // sys.ids // normal.ids;
  # DynamicUser= services get a fixed id from systemd's dynamic range.
  dynamicNames = builtins.filter (
    n:
    (svcs.${n}.serviceConfig.DynamicUser or false)
    && !(config.users.users ? ${svcs.${n}.serviceConfig.User or n})
  ) applianceNames;
  dynamicIds = lib.listToAttrs (lib.imap0 (i: n: lib.nameValuePair n (61184 + i)) dynamicNames);

  uids = allocate config.users.users (u: u.uid) (u: !u.isNormalUser);
  gids = allocate config.users.groups (g: g.gid) (_: true);

  service =
    name:
    let
      unit = svcs.${name};
      self = "${name}.service";
      sc = unit.serviceConfig;
      p = msg: "service '${name}': ${msg}";

      dynamic = dynamicIds ? ${name};
      user = sc.User or (if sc.DynamicUser or false then name else "root");
      userCfg = config.users.users.${user} or null;
      group = sc.Group or (if userCfg == null then (if dynamic then user else "root") else userCfg.group);
      groupCfg = config.users.groups.${group} or null;
      extraGroupNames = unique (
        (if userCfg == null then [ ] else userCfg.extraGroups)
        ++ attrNames (filterAttrs (_: g: elem user g.members) config.users.groups)
        ++ concatMap (lib.splitString " ") (list (sc.SupplementaryGroups or [ ]))
      );
      extraGroups = builtins.filter (g: g != group && g != "") extraGroupNames;

      type = sc.Type or (if sc ? ExecStart then "simple" else "oneshot");
      stdio = builtins.filter (k: sc ? ${k}) [
        "StandardOutput"
        "StandardError"
      ];
      ofClass = class: filterAttrs (k: _: keyClass k == class) sc;
      unknownKeys = attrNames (ofClass "unknown");
      unknownUnitKeys = builtins.filter (
        k: !(elem k unitConfigKeys || hasPrefix "StartLimit" k || hasPrefix "X-" k)
      ) (attrNames unit.unitConfig);
      empty = what: v: optional (v != [ ]) (p "${what} = [ ${concatStringsSep " " v} ] is not supported");

      # Start order among appliance services: After=, others' Before=, and
      # targets in between.
      after = unique (
        builtins.filter (u: u != self) (
          builtins.filter (u: elem u applianceUnits) unit.after
          ++ builtins.filter (o: elem self allUnits.${o}.before) applianceUnits
          ++ concatMap targetMembers (builtins.filter (u: elem u applianceTargets) unit.after)
        )
      );
      requires = builtins.filter (u: elem u after) (
        unit.requires ++ builtins.filter (o: elem self allUnits.${o}.requiredBy) applianceUnits
      );

      problems =
        optional (unknownKeys != [ ]) (
          p "unsupported serviceConfig keys: ${concatStringsSep ", " unknownKeys}"
        )
        ++ optional (unknownUnitKeys != [ ]) (
          p "unsupported unitConfig keys: ${concatStringsSep ", " unknownUnitKeys}"
        )
        ++ optional (
          !(elem type [
            "simple"
            "exec"
            "idle"
            "notify"
            "notify-reload"
            "oneshot"
            "forking"
            "dbus"
          ])
        ) (p "Type=${type} is not supported")
        ++ optional (
          !(elem (sc.Restart or "no") [
            "no"
            "always"
            "on-failure"
            "on-success"
            "on-abnormal"
            "on-abort"
          ])
        ) (p "Restart=${sc.Restart} is not supported")
        ++ optional (type == "oneshot" && (sc.Restart or "no") != "no") (
          p "Restart= on a oneshot service is not supported"
        )
        ++ map (k: p "${k}=${toString sc.${k}} is not supported") (
          builtins.filter (k: !(elem sc.${k} consoleLike)) stdio
        )
        ++ optional ((sc.StandardInput or "null") != (if perConnection then "socket" else "null")) (
          p "StandardInput=${sc.StandardInput} is not supported"
        )
        ++ map (u: p "conflicts with ${u}, which is also in the appliance") (
          builtins.filter (u: elem u applianceUnits) unit.conflicts
        )
        ++ empty "bindsTo" unit.bindsTo
        ++ empty "onFailure" unit.onFailure
        ++ empty "startAt" (list unit.startAt)
        ++ optional (socket != null && acceptEach != perConnection) (
          p (
            if acceptEach then
              "its socket unit has Accept=true, which starts ${name}@ for each connection; name that unit instead"
            else
              "is a template unit, but its socket unit does not have Accept=true"
          )
        )
        ++ optional (perConnection && socket == null) (p "is a template unit with no socket unit to start it")
        ++ optional (perConnection && (sc.StandardInput or "null") != "socket") (
          p "is started for each connection but does not take it as StandardInput=socket"
        )
        ++ optional (perConnection && (sc.Restart or "no") != "no") (
          p "Restart= on a per-connection service is not supported"
        )
        ++ optional (socketUnknown != [ ]) (
          p "unsupported socketConfig keys: ${concatStringsSep ", " socketUnknown}"
        )
        ++ optional (socket != null && listen == [ ]) (p "its socket unit listens on nothing")
        ++ optional (socket != null && !(elem "sockets.target" socket.wantedBy)) (
          p "its socket unit is not wanted by sockets.target"
        )
        ++ optional (config.systemd.timers ? ${name}) (p "timer activation is not supported")
        ++ optional (config.systemd.paths ? ${name}) (p "path activation is not supported")
        ++ optional (userCfg == null && !dynamic) (p "User=${user} is not declared in users.users")
        ++ optional (groupCfg == null && !(dynamic && group == user)) (
          p "Group=${group} is not declared in users.groups"
        )
        ++ map (g: p "supplementary group '${g}' is not declared in users.groups") (
          builtins.filter (g: !(gids ? ${g})) extraGroups
        );

      sandboxing = ofClass "sandboxing";
      reload = ofClass "reload";
      stop = ofClass "stop" // lib.optionalAttrs (unit.partOf != [ ]) { PartOf = 1; };
      resources = ofClass "resource-control";
      startLimit = filterAttrs (k: _: hasPrefix "StartLimit" k) unit.unitConfig;
      runtimeDir =
        sc ? RuntimeDirectory
        && (sc.Restart or "no") != "no"
        && !(elem (sc.RuntimeDirectoryPreserve or "no") [
          "yes"
          "restart"
          true
        ]);
      # The unit's socket unit, if it has one: what it listens on is opened
      # by PID 1 and handed to the service as systemd does (LISTEN_FDS).
      # A template unit (name@) is the per-connection service of the
      # socket unit without the @, which must then say Accept=true: PID 1
      # accepts and starts one process of the unit for each connection,
      # with the connection as its standard input and output.
      perConnection = lib.hasSuffix "@" name;
      socketUnit = config.systemd.sockets.${lib.removeSuffix "@" name} or null;
      socket = if socketUnit != null && socketUnit.enable then socketUnit else null;
      socketCfg = if socket == null then { } else socket.socketConfig;
      listen =
        if socket == null then
          [ ]
        else
          map (address: {
            type = "stream";
            address = toString address;
          }) (socket.listenStreams ++ list (socketCfg.ListenStream or [ ]))
          ++ map (address: {
            type = "datagram";
            address = toString address;
          }) (socket.listenDatagrams ++ list (socketCfg.ListenDatagram or [ ]));
      acceptEach = elem (socketCfg.Accept or false) [
        true
        "true"
        "yes"
        "1"
        "on"
      ];
      socketUnknown = builtins.filter (
        k:
        !(
          elem k [
            "ListenStream"
            "ListenDatagram"
            "Accept"
          ]
          # How fast systemd lets a socket start its service: no limit here.
          || (perConnection && hasPrefix "TriggerLimit" k)
        )
      ) (attrNames socketCfg);
      a = suffix: statement: detail: {
        id = "service/${name}/${suffix}";
        statement = "${name} ${statement}${
          optionalString (detail != { }) ": ${concatStringsSep ", " (attrNames detail)}"
        }.";
        source = "systemd.services.${name}";
        guard = "none: the settings are not enforced";
      };
    in
    {
      inherit problems;
      assumptions =
        optional (sandboxing != { }) (
          a "sandboxing" "behaves the same without its systemd sandboxing" sandboxing
        )
        ++ optional (type == "dbus") (
          a "message-bus"
            "works without a D-Bus system bus, which the image does not run, and counts as started when its program starts, not when it takes its bus name"
            { }
        )
        ++ optional (reload != { }) (a "reload" "is never reloaded" reload)
        ++ optional (socket != null && !perConnection) (
          a "socket"
            "is started at boot with its sockets already listening, where systemd would start it at the first connection"
            { }
        )
        ++ optional (socket != null && perConnection) (
          a "socket"
            "does not need its instance name (%i is empty), REMOTE_ADDR or REMOTE_PORT, and is given no limit on connections at once or on how fast they come"
            { }
        )
        ++ optional (stop != { }) (
          a "stop"
            "is stopped only when the whole machine is asked to stop, by its KillSignal to all its processes and SIGKILL after TimeoutStopSec, whatever KillMode and ExecStop say; start timeouts are not enforced, and processes it leaves behind when it exits by itself are not killed"
            stop
        )
        ++ optional (resources != { }) (
          a "resource-control" "runs without its cgroup resource controls" resources
        )
        ++ optional (startLimit != { }) (
          a "start-limit" "is restarted without a start rate limit" startLimit
        )
        ++ optional dynamic (
          a "dynamic-user"
            "runs as uid ${toString dynamicIds.${name}}, fixed at build time, and behaves the same without the sandboxing DynamicUser= implies"
            { }
        )
        ++ optional runtimeDir (
          a "runtime-directory" "finds the contents of its RuntimeDirectory still there after a restart" { }
        );
      carried = lib.optionalAttrs (listen != [ ]) { inherit listen; accept = perConnection; } // {
        inherit
          name
          type
          after
          requires
          ;
        uid = if dynamic then dynamicIds.${name} else uids.${user} or null;
        gid = if dynamic && group == user then dynamicIds.${name} else gids.${group} or null;
        conditions = filterAttrs (k: _: hasPrefix "Condition" k) unit.unitConfig;
        groups = map (g: {
          name = g;
          gid = gids.${g} or null;
        }) extraGroups;
        description = unit.description;
        # How the image stops the unit when the machine is asked to stop.
        stop =
          lib.optionalAttrs (sc ? KillSignal) { signal = toString sc.KillSignal; }
          // lib.optionalAttrs (sc ? TimeoutStopSec || sc ? TimeoutSec) {
            timeout = sc.TimeoutStopSec or sc.TimeoutSec;
          };
        user = {
          name = user;
          inherit group;
          home = strip (userCfg.home or "/");
          shell = strip (
            if userCfg == null then
              "/run/current-system/sw/bin/nologin"
            else if userCfg.shell ? shellPath then
              "${userCfg.shell}${userCfg.shell.shellPath}"
            else
              toString userCfg.shell
          );
        };
        explicitUser = sc ? User;
        # NixOS puts systemd's own programs on every unit's PATH. The image
        # has no systemd for them to talk to, so they are left out;
        # otherwise every closure would contain all of systemd. PATH is put
        # together again from the unit's `path`, as NixOS does it: taking
        # the entry out of the finished string would keep the dependency.
        environment =
          let
            env = filterAttrs (k: v: !(elem k profileEnv) && v != null) unit.environment;
            path = builtins.filter (p: toString p != toString config.systemd.package) unit.path;
          in
          env
          // lib.optionalAttrs (env ? PATH) {
            PATH = "${lib.makeBinPath path}:${lib.makeSearchPathOutput "bin" "sbin" path}";
          };
        serviceConfig =
          ofClass "carried" // lib.optionalAttrs dynamic { NoNewPrivileges = true; };
      };
    };

  services = map service applianceNames;

  interfaces = lib.concatLists (
    lib.mapAttrsToList (
      ifname: i:
      map (a: {
        name = ifname;
        inherit (a) address prefixLength;
      }) i.ipv4.addresses
    ) config.networking.interfaces
  );

  # What the carried services say, as text without string context: used to
  # find the /etc files and directories they name.
  mentionText = strip (
    builtins.toJSON (
      map (s: s.carried.serviceConfig) services
      # and the scripts NixOS wraps for them, which are files by the time the
      # unit names them
      ++ map (
        n:
        let
          u = svcs.${n} or { };
        in
        [
          (u.preStart or "")
          (u.script or "")
          (u.postStart or "")
        ]
      ) applianceNames
    )
  );
  mentionedPaths = builtins.filter (t: builtins.isString t && lib.hasPrefix "/etc/" t) (
    builtins.split "[^A-Za-z0-9_./+-]+" mentionText
  );
  # environment.etc entries the services name, by file or by a directory
  # above it, are carried without being listed.
  etcEntries = filterAttrs (_: e: e.enable) config.environment.etc;
  etcMentioned = attrNames (
    filterAttrs (
      _: e:
      lib.any (
        t: t == "/etc/${e.target}" || lib.hasPrefix "${lib.removeSuffix "/" t}/" "/etc/${e.target}"
      ) mentionedPaths
    ) etcEntries
  );
  # And every entry this configuration adds on top of a bare NixOS system:
  # a module that writes /etc/mosquitto/acl.conf wants it there, whether or
  # not any unit setting names it (a config file in the store may). What a
  # bare system has in /etc belongs to the system the appliance leaves
  # behind (assumption "system-options").
  bare = import "${pkgs.path}/nixos/lib/eval-config.nix" {
    inherit pkgs;
    inherit (pkgs.stdenv.hostPlatform) system;
    modules = [
      {
        system.stateVersion = config.system.stateVersion;
        boot.loader.grub.enable = false;
        fileSystems."/".device = "none";
      }
    ];
  };
  bareEtc = attrNames (filterAttrs (_: e: e.enable) bare.config.environment.etc);
  etcAdded = builtins.filter (n: !(elem n bareEtc)) (attrNames etcEntries);
  etcCarried = unique (cfg.etc ++ etcMentioned ++ etcAdded);

  # Every declared account, so a daemon that looks a user up by name finds it
  # under the id NixOS would give it.
  accounts = {
    users = lib.mapAttrsToList (n: u: {
      name = n;
      uid = uids.${n};
      gid = gids.${u.group} or 65534;
      home = u.home;
      shell = strip (toString (u.shell or "/bin/sh"));
    }) config.users.users;
    groups = lib.mapAttrsToList (n: g: {
      name = n;
      gid = gids.${n};
      inherit (g) members;
    }) config.users.groups;
  };

  # systemd-tmpfiles rules that make a directory or a link, for an owner
  # the configuration declares: what a service finds in place on NixOS
  # before it starts (samba's /var/lock/samba, through the link /var/lock
  # that NixOS makes to /run/lock). Rules of any other kind, and rules
  # whose path is a pattern, are part of the system the appliance leaves
  # behind (assumption "system-options").
  serviceUsers = unique (map (s: s.carried.user.name) services);
  tmpfilesLines =
    config.systemd.tmpfiles.rules
    ++ lib.concatLists (
      lib.mapAttrsToList (
        _: paths:
        lib.concatLists (
          lib.mapAttrsToList (
            path: types:
            lib.mapAttrsToList (
              type: r:
              "${type} ${path} ${r.mode or "-"} ${r.user or "-"} ${r.group or "-"} ${r.age or "-"} ${r.argument or ""}"
            ) types
          ) paths
        )
      ) config.systemd.tmpfiles.settings
    );
  directories = concatMap (
    line:
    let
      f = builtins.filter (x: builtins.isString x && x != "") (builtins.split "[ \t]+" line);
      at = i: if builtins.length f > i then builtins.elemAt f i else "-";
      type = lib.head (lib.stringToCharacters (at 0));
      link = type == "L";
      # tmpfiles.d allows the path to be quoted.
      path = strip (
        lib.removeSuffix "\"" (lib.removePrefix "\"" (lib.removeSuffix "'" (lib.removePrefix "'" (at 1))))
      );
      owner =
        table: name:
        if name == "-" || name == "root" then
          0
        else if builtins.match "[0-9]+" name != null then
          lib.toInt name
        else
          table.${name} or null;
      uid = owner uids (at 3);
      gid = owner gids (at 4);
    in
    optional
      (
        f != [ ]
        && (
          link
          || elem type [
            "d"
            "D"
            "v"
            "q"
            "Q"
          ]
        )
        && builtins.match ".*[%*?[].*" path == null
        && lib.hasPrefix "/" path
        && uid != null
        && gid != null
        && (link -> at 6 != "-")
      )
      (
        {
          inherit path uid gid;
          mode = if at 2 == "-" then "0755" else lib.removePrefix ":" (lib.removePrefix "~" (at 2));
        }
        // lib.optionalAttrs link { target = at 6; }
      )
  ) tmpfilesLines
  # Home directories NixOS creates at activation (users.users.<name>.createHome)
  # for the carried services' users.
  ++ concatMap (
    name:
    let
      u = config.users.users.${name} or { };
    in
    optional ((u.createHome or false) && name != "root" && uids ? ${name}) {
      path = u.home;
      mode = "0${u.homeMode or "700"}";
      uid = uids.${name};
      gid = gids.${u.group} or 65534;
    }
  ) serviceUsers;

  otherUnits = builtins.filter (n: !(elem n applianceNames)) (
    attrNames (filterAttrs (_: u: u.wantedBy != [ ] || u.requiredBy != [ ]) svcs)
  );
  allocated =
    kind: ids: accounts: idOf:
    lib.mapAttrsToList (n: id: "${kind} ${n}=${toString id}") (
      filterAttrs (n: _: idOf accounts.${n} == null) ids
    );

  systemAssumptions = [ {
    id = "ring0";
    statement =
      "The services run in ring 0. No hardware boundary separates them from the kernel or, through it, "
      + "from each other: users, capabilities and file permissions hold only against a service that "
      + "makes system calls and does not otherwise touch kernel memory. CPU vulnerability mitigations "
      + "are off, the services do not use the GS segment or the legacy vsyscall page.";
    source = "every program of the closure is linked into the kernel image";
    guard = "none";
  } {
    id = "build-platform-paths";
    statement =
      "Store paths of the machine that built the packages (those holding a file linked against a C "
      + "library other than the package set's) are in the closure only because a package recorded a "
      + "tool it was built with. The image leaves them out, and nothing in it runs, loads or reads "
      + "them. The closure's `foreign` file lists them.";
    source = "nixamura source-closure";
    guard = "none";
  } ] ++ lib.optional cfg.machineCodePrograms {
    id = "machine-code-programs";
    statement =
      "Programs of the closure that carry no LLVM bitcode of their link (the output of a compiler "
      + "other than the package set's C and C++ compiler, or a statically linked program) are not "
      + "linked into the kernel image. They stay executable files, run in ring 0 as the machine "
      + "code their package built, and are specialized only as far as the image's set of system "
      + "calls. The projection's `carried` file lists them. The shared objects those programs "
      + "load are files of the image as well; a program that is linked in and opens a shared "
      + "object by a name it computes cannot open one of those.";
    source = "nixamura.machineCodePrograms; nixamura source-programs";
    guard = "none";
  } ++ [ {
    id = "dlopen-order";
    statement =
      "A dynamic loader binds the names of a library when the library is first loaded, so for a "
      + "library that several of the shared objects a program can dlopen bring along, the bindings can "
      + "depend on which of them a process opens first. The image is built before any process runs: "
      + "such a library is bound as it would be if the first of those objects, in the order the build "
      + "considers them (the ones the program names, then by path), were opened first. The build log "
      + "of the projection names each library for which another order would bind differently.";
    source = "nixamura source-bind";
    guard = "none";
  }
    {
      id = "services";
      statement =
        "The appliance is nixamura.services and the units they want or require: "
        + "${concatStringsSep ", " applianceNames}. They do not depend on any other unit of the "
        + "NixOS system: ${concatStringsSep ", " otherUnits}.";
      source = "nixamura.services; evaluated systemd.services";
      guard = "none";
    }
    {
      id = "system-options";
      statement =
        "Nothing configured outside those services affects them. /bin/sh, /usr/bin/env, declared "
        + "users and groups, the /etc entries the configuration adds to a bare system or nixamura.etc lists, and tmpfiles "
        + "rules that make a directory or a link are carried, and so is every filesystem on a disk "
        + "(fileSystems entries with a /dev device, other than the root); other /etc files, sysctls, other "
        + "tmpfiles rules, mounts that are not on a disk, PAM and security wrappers are not.";
      source = "the rest of the NixOS configuration";
      guard = "none";
    }
    {
      id = "name-service";
      statement =
        "Users, groups and host names resolve from generated /etc files only; "
        + "there is no DNS resolver and no name service daemon.";
      source = "generator";
      guard = "none";
    }
    {
      id = "locale-and-time-zone";
      statement = "Services run in the C locale and UTC; no locale archive or tzdata is in the image.";
      source = "generator";
      guard = "none";
    }
    {
      id = "logging";
      statement = "Service stdout and stderr go to the kernel console, not to journald.";
      source = "generator";
      guard = "none";
    }
  ]
  ++ optional (fw.enable && (fw.checkReversePath != false || fw.logRefusedConnections)) {
    id = "firewall-extras";
    statement =
      "The firewall's input rules are compiled into the image; its reverse-path filter "
      + "and its logging of refused connections are not.";
    source = "networking.firewall";
    guard = "none";
  };

  # networking.firewall as NixOS's input chain applies it: loopback and
  # trusted interfaces, established and related connections, the allowed
  # ports, ping, and IPv6's control messages. Everything else is dropped.
  fw = config.networking.firewall;
  fwPorts = i: {
    tcp = i.allowedTCPPorts;
    udp = i.allowedUDPPorts;
    tcpRanges = map (r: [ r.from r.to ]) i.allowedTCPPortRanges;
    udpRanges = map (r: [ r.from r.to ]) i.allowedUDPPortRanges;
  };
  firewall =
    if !fw.enable then
      null
    else
      {
        trusted = fw.trustedInterfaces;
        ping = fw.allowPing;
        ports = fwPorts fw;
        interfaces = mapAttrs (_: fwPorts) fw.interfaces;
      };
  fwOwn = option: lib.all (file: hasPrefix "${toString pkgs.path}/nixos/" (toString file)) option.files;
  firewallProblems = optionals fw.enable (
    optional (config.networking.nftables.enable or false) "networking.nftables is not supported; the firewall is compiled from the networking.firewall options"
    # NixOS's own modules put clean-up commands for features that are off
    # into these two options; only text from elsewhere is a rule we lack.
    ++ optional (
      !(fwOwn options.networking.firewall.extraCommands && fwOwn options.networking.firewall.extraStopCommands)
    ) "networking.firewall.extraCommands and extraStopCommands are not supported"
    ++ optional config.networking.nat.enable "networking.nat is not supported"
    ++ optional ((fw.extraInputRules or "") != "") "networking.firewall.extraInputRules is not supported"
    ++ optional fw.rejectPackets "networking.firewall.rejectPackets is not supported; refused packets are dropped"
    ++ optional (fw.pingLimit != null) "networking.firewall.pingLimit is not supported"
    ++ optional (fw.filterForward or false) "networking.firewall.filterForward is not supported"
    ++ optional (fw.extraPackages != [ ]) "networking.firewall.extraPackages is not supported"
  );

  # Disks. A fileSystems entry on a block device, other than the root (which
  # is the image itself), is state that outlives the image: it is mounted
  # before any service starts, or the build fails.
  diskMounts = lib.sort (a: b: a.mountPoint < b.mountPoint) (
    builtins.filter (f: f.mountPoint != "/" && hasPrefix "/dev/" (toString f.device)) (
      builtins.attrValues config.fileSystems
    )
  );
  volumeFlags = {
    defaults = [ ];
    rw = [ ];
    ro = [ "MS_RDONLY" ];
    noatime = [ "MS_NOATIME" ];
    nodev = [ "MS_NODEV" ];
    nosuid = [ "MS_NOSUID" ];
    noexec = [ "MS_NOEXEC" ];
  };
  volumeOptions = f: builtins.filter (o: !(hasPrefix "x-" o)) (lib.unique f.options);
  volumes = map (f: {
    inherit (f) mountPoint device fsType;
    flags = lib.unique (concatMap (o: volumeFlags.${o} or [ ]) (volumeOptions f));
  }) diskMounts;
  volumeProblems = concatMap (
    f:
    let
      p = m: "fileSystems.\"${f.mountPoint}\": ${m}";
    in
    optional (f.fsType != "ext4") (p "fsType ${f.fsType} is not supported (ext4 is)")
    ++ optional (builtins.match "/dev/vd[a-z]" (toString f.device) == null) (
      p "device ${toString f.device} is not supported (a virtio disk, /dev/vda to /dev/vdz, is)"
    )
    ++ map (o: p "mount option ${o} is not supported") (
      builtins.filter (o: !(volumeFlags ? ${o})) (volumeOptions f)
    )
  ) diskMounts;

  assumptions = systemAssumptions ++ concatMap (s: s.assumptions) services;
  unacknowledged = builtins.filter (a: !(elem a.id cfg.assume)) assumptions;
  stale = builtins.filter (id: !(elem id (map (a: a.id) assumptions))) cfg.assume;

  problems =
    optional (cfg.services == [ ]) "nixamura.services is empty"
    ++ optional (pkgs.config.allowNonSource or true) (
      "packages may be prebuilt binaries; set nixpkgs.config.allowNonSource = false"
    )
    ++ optional config.networking.useDHCP "networking.useDHCP must be false; addresses are static facts"
    ++ optional (
      builtins.length interfaces != 1
    ) "exactly one interface with one static IPv4 address is supported"
    ++ optional (config.networking.defaultGateway == null) "networking.defaultGateway must be set"
    ++ closureProblems
    ++ firewallProblems
    ++ volumeProblems
    ++ map (n: "nixamura.etc lists '${n}', which is not in environment.etc") (
      builtins.filter (n: !(config.environment.etc ? ${n})) cfg.etc
    )
    ++ concatMap (s: s.problems) services
    ++ map (id: "nixamura.assume lists '${id}', which does not apply to this configuration") stale
    ++ optionals (unacknowledged != [ ]) [
      (
        "the image relies on assumptions that are neither derived nor guarded. "
        + "Acknowledge each by adding its id to nixamura.assume, or change the configuration:\n"
        + concatStringsSep "\n" (map (a: "    \"${a.id}\"  # ${a.statement}") unacknowledged)
      )
    ];
in
if idsOnly then
  map (a: a.id) assumptions
else if problems != [ ] then
  throw "nixamura cannot specialize this configuration:\n${
    concatStringsSep "\n" (map (m: "  - ${m}") problems)
  }"
else
  {
    schema = "nixamura.closure/v2";
    system = pkgs.stdenv.hostPlatform.system;
    inherit (cfg) platform cpus;
    ring0 = true;
    hostName = config.networking.hostName;
    kernelParams = config.boot.kernelParams;
    network = {
      interface = builtins.head interfaces;
      defaultGateway = config.networking.defaultGateway.address;
      ipv6 = config.networking.enableIPv6;
    };
    inherit firewall volumes;
    services = map (s: s.carried) services;
    roots = cfg.services;
    # Paths every NixOS program may assume, as symlinks into the store.
    links = {
      "/bin/sh" = "${config.environment.binsh}";
    }
    // lib.optionalAttrs (config.environment.usrbinenv != null) {
      "/usr/bin/env" = "${config.environment.usrbinenv}";
    }
    // lib.listToAttrs (
      map (
        n: lib.nameValuePair "/etc/${config.environment.etc.${n}.target}" "${config.environment.etc.${n}.source}"
      ) etcCarried
    );
    inherit accounts directories;
    targets = applianceTargets;
    # Ids NixOS would assign at activation time, assigned here instead.
    allocatedIds =
      allocated "user" uids config.users.users (u: u.uid)
      ++ allocated "group" gids config.users.groups (g: g.gid);
    # Recorded for the manifest only: no string context, so nothing here pulls
    # store paths into the image.
    assumptions = stripDeep assumptions;
  }
