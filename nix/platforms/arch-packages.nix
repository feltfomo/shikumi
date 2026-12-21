# the Arch Linux Archive's snapshot of 2026-12-01, the day of its bootstrap tarball: each package
# with the SHA-256 that day's `core` or `extra` database gives it. `system` is the closure of what
# the Arch machine's disk installs over the bootstrap, and `nix` the closure of what
# `pacman -S nix` can need. pacman installs only the packages a root lacks.
{
  system = [
    {
      repo = "core";
      file = "acl-2.4.0-1-x86_64.pkg.tar.zst";
      sha256 = "dca9ec50cf51243b86a67367a55e78b1851d31240b1edaf9c011f8511765d999";
    }
    {
      repo = "core";
      file = "archlinux-keyring-20260909-1-any.pkg.tar.zst";
      sha256 = "6a8ea16f51d3b305c18322d5884ca959f12c32a3f186873090fdc18465605293";
    }
    {
      repo = "core";
      file = "attr-2.6.0-1-x86_64.pkg.tar.zst";
      sha256 = "0db32b421f67000950f7b55b531291ce8c13985c5444425b22dce94d485daed1";
    }
    {
      repo = "core";
      file = "audit-4.2.1-1-x86_64.pkg.tar.zst";
      sha256 = "6b2f7e400336d05bf9a4b1b65015e4a7ac3a3842fbc67790913f9748513b964e";
    }
    {
      repo = "core";
      file = "base-3-3-any.pkg.tar.zst";
      sha256 = "e144d83f03b1a003d31bf9c83990bfe0a503bb7bd8721dee88d72c74606acd37";
    }
    {
      repo = "core";
      file = "bash-5.3.20-1-x86_64.pkg.tar.zst";
      sha256 = "73a67dc509ed4a6dd64e4c7eca2895643f48083940f49431782ce78c4d4619e1";
    }
    {
      repo = "core";
      file = "binutils-2.47-4-x86_64.pkg.tar.zst";
      sha256 = "d9508ad848fd6c31473ac0925cf8c3ec0d2a71bbbb5c7e39274186338a285660";
    }
    {
      repo = "core";
      file = "brotli-1.2.1-1-x86_64.pkg.tar.zst";
      sha256 = "dff80818057da76e93c90045f7d9eef0469c35caa03b153cae02ba47bd3c4db2";
    }
    {
      repo = "core";
      file = "bzip2-1.0.8-6-x86_64.pkg.tar.zst";
      sha256 = "8779003d659c441b952095c19907603a738c1366f25cc51be3fd139fa4e95748";
    }
    {
      repo = "core";
      file = "ca-certificates-20240618-1-any.pkg.tar.zst";
      sha256 = "982005bd5ecc998c05f561b57bb58b4457407779727e3c3d59e926d34a8b0712";
    }
    {
      repo = "core";
      file = "ca-certificates-mozilla-3.134-1-x86_64.pkg.tar.zst";
      sha256 = "21665aaa2a4d08b7d0cab6aaf014748c05bde1871dd6caa0686995a81264623b";
    }
    {
      repo = "core";
      file = "ca-certificates-utils-20240618-1-any.pkg.tar.zst";
      sha256 = "aabd5b2b7030716ccdd465d607e734e851fe4a01adf8293a3968fe22eb89ce9b";
    }
    {
      repo = "core";
      file = "coreutils-9.12-3-x86_64.pkg.tar.zst";
      sha256 = "cc26997b36bff4a8e175f7daaf060551b74cc6332e034fa1e4267f988b934ed3";
    }
    {
      repo = "core";
      file = "cryptsetup-2.8.9-1-x86_64.pkg.tar.zst";
      sha256 = "23db777b92977e48a9445db5fa2b4571868b9f3e849f7bca106c98c71fcb4ee5";
    }
    {
      repo = "core";
      file = "curl-8.23.0-2-x86_64.pkg.tar.zst";
      sha256 = "4d2bbf66b26c6dc7236e505c9d80644d3da6a28473c690365324edf276a68775";
    }
    {
      repo = "core";
      file = "dbus-1.16.4-1-x86_64.pkg.tar.zst";
      sha256 = "04917312c828d336d78269cb1ccefa508a2dc4bca6de611c3988734b752337d4";
    }
    {
      repo = "core";
      file = "dbus-broker-37-3-x86_64.pkg.tar.zst";
      sha256 = "c3a915bb57188e6a43b9df25c0bf11f87528bc20ac50718b1772ce917c6d6117";
    }
    {
      repo = "core";
      file = "dbus-broker-units-37-3-x86_64.pkg.tar.zst";
      sha256 = "f3f73e7c8169f54e3e5447d266917ae7454bd984fc0ede0f85e2ca60e21d97df";
    }
    {
      repo = "core";
      file = "dbus-units-37-3-x86_64.pkg.tar.zst";
      sha256 = "b3c4dee19391724893993ed993522846368bb38257daae4182de980255a995cc";
    }
    {
      repo = "core";
      file = "device-mapper-2.03.44-1-x86_64.pkg.tar.zst";
      sha256 = "8cdc3e90c1ad75ea0c3e563645ac519b5517ee5dd0f817fb39e54f16d79678b1";
    }
    {
      repo = "core";
      file = "diffutils-3.12-2-x86_64.pkg.tar.zst";
      sha256 = "53830e09d46ceccde48a0fc1dcee026902e2a639a1b8a5e2a091d2a9d90b6967";
    }
    {
      repo = "core";
      file = "e2fsprogs-1.47.4-1-x86_64.pkg.tar.zst";
      sha256 = "a78971bbbe0ae89d15a0cbbc952e64462edc5a6f991c1bb9cefd0539ca548bd4";
    }
    {
      repo = "core";
      file = "expat-2.10.0-1-x86_64.pkg.tar.zst";
      sha256 = "d6abf3bcd65696164476cbe1757eb669e2c25b748d2ac22c4029301fcfca29f0";
    }
    {
      repo = "core";
      file = "file-5.48-1-x86_64.pkg.tar.zst";
      sha256 = "b77fe84e1dda2f32fcd11a004347c0a0c6bb9806376533c78abd78b4ea779af2";
    }
    {
      repo = "core";
      file = "filesystem-2025.10.12-1-any.pkg.tar.zst";
      sha256 = "6b6c3fee7432204840d3b6afc9bc1a68c28f591a47fb220071715c40cca956df";
    }
    {
      repo = "core";
      file = "findutils-4.11.0-1-x86_64.pkg.tar.zst";
      sha256 = "76ac56a7f03039d163306701e5c02777b9b7170ad5388e66e46c363dd2792edf";
    }
    {
      repo = "core";
      file = "gawk-5.4.1-1-x86_64.pkg.tar.zst";
      sha256 = "875761229b80b29078cd1fafc35a07add9ac4c2dbb9a429bd0b72ddcc14a31bd";
    }
    {
      repo = "core";
      file = "gcc-libs-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "dbeca7c4844e3112de98ba95f7c2b2618f4dd2b9c693c34076b7ba51ddf4611e";
    }
    {
      repo = "core";
      file = "gdbm-1.26-2-x86_64.pkg.tar.zst";
      sha256 = "7bb8768fc7f617c580ae4c7902aed5413984a8374915da42beeecbb085c2a29e";
    }
    {
      repo = "core";
      file = "gettext-1.0-2-x86_64.pkg.tar.zst";
      sha256 = "bf1bd9d2f096f1446a645a89a26663371ab6ef78a8ed4b1c3f006b60569a2e28";
    }
    {
      repo = "core";
      file = "glib2-2.90.2-1-x86_64.pkg.tar.zst";
      sha256 = "b395f016a950c9f35a3bc149a2b0828d7c7584ca0d07478fe6fa29eb33a9eba5";
    }
    {
      repo = "core";
      file = "glibc-2.44+r78+gfcfb867c58ab-1-x86_64.pkg.tar.zst";
      sha256 = "b6db2293b5c5dde6e0fe2c7e1f916b01a2dd3775f089640d8f8aa7c891057ae0";
    }
    {
      repo = "core";
      file = "gmp-6.3.0-3-x86_64.pkg.tar.zst";
      sha256 = "2969061e117d2a8c19d89427b0b88e1c956a6269bc0602087d41aecd15097064";
    }
    {
      repo = "core";
      file = "gnulib-l10n-20241231-1-any.pkg.tar.zst";
      sha256 = "86e6ea818cb331171018bef6e4486c1176064655e0d459bcecc9cc9c2bb74a2c";
    }
    {
      repo = "core";
      file = "gnupg-2.4.9-4-x86_64.pkg.tar.zst";
      sha256 = "5c52520b4856eea5e12fc9f70eab9eafb5586725cce8ffc1ae3746cfce115dc1";
    }
    {
      repo = "core";
      file = "gnutls-3.8.14-1-x86_64.pkg.tar.zst";
      sha256 = "2afa42b2de696940f51663982ffb77e45e5a9297ef1f426f737bcc12d015766b";
    }
    {
      repo = "core";
      file = "gpgme-2.3.1-1-x86_64.pkg.tar.zst";
      sha256 = "b3899143ff1caf8d6ddc1957d6ad0a664a6e9bb2b8da75d322c977130d11f1a4";
    }
    {
      repo = "core";
      file = "grep-3.12-2-x86_64.pkg.tar.zst";
      sha256 = "9dd8a5dad99e8d388b1fb1406919de218d30c7e49924f615a12d3f2deaaecfe2";
    }
    {
      repo = "core";
      file = "grub-2:2.16-1-x86_64.pkg.tar.zst";
      sha256 = "ba96d8453efb54ec909a5d11598b8032c5b30c6654170bd5e6438d4b01bc0ffd";
    }
    {
      repo = "core";
      file = "gzip-1.15-1-x86_64.pkg.tar.zst";
      sha256 = "4a2d1fd90458bf9751b9aca418f8e8ae6d570cb4a406bd7dc646ad7162a720fa";
    }
    {
      repo = "core";
      file = "hwdata-0.412-1-any.pkg.tar.zst";
      sha256 = "cce4809b7fa0146464f41f5d6bd643e11624311007f79e8927818b438d7a6092";
    }
    {
      repo = "core";
      file = "iana-etc-20260617-1-any.pkg.tar.zst";
      sha256 = "f451da19de46e77177d959239e03b6ee837c93966ac72ca0b80a1e9a32abeb67";
    }
    {
      repo = "core";
      file = "icu-78.3-1-x86_64.pkg.tar.zst";
      sha256 = "118fe41efa6c550f3fe67893946dcea2c6cbb5272299a6ddf4160fb17f3e4bb0";
    }
    {
      repo = "core";
      file = "iproute2-7.3.0-1-x86_64.pkg.tar.zst";
      sha256 = "e7afcf7bee5976e3c01053e46ebd396091a5341e5f267210eff251902aca65e9";
    }
    {
      repo = "core";
      file = "iptables-1:1.8.13-1-x86_64.pkg.tar.zst";
      sha256 = "c827ed573b29dd488317da6b61be22c5d12154378b6bceda35ced834e8bbbc94";
    }
    {
      repo = "core";
      file = "iputils-20250605-1-x86_64.pkg.tar.zst";
      sha256 = "7b7ef18785a9fb7767ecf793a9c87b474eec64440a55258f5c127861100d3933";
    }
    {
      repo = "core";
      file = "jansson-2.15.1-1-x86_64.pkg.tar.zst";
      sha256 = "ff1ff9da9ec0520b30cc4add6160ba5a171d9a478408863a2d99b61f5bb9866b";
    }
    {
      repo = "core";
      file = "json-c-0.19-1-x86_64.pkg.tar.zst";
      sha256 = "a2ebb9395bfc18a29abd21b6dd756519114e4e6241d6321588ada285ded4d63f";
    }
    {
      repo = "core";
      file = "kbd-2.10.0-1-x86_64.pkg.tar.zst";
      sha256 = "9322a5fb74f43341835d22d3ea0cf1d88d91eb4c98ab9fcb816955e2159b4b41";
    }
    {
      repo = "core";
      file = "keyutils-1.6.3-4-x86_64.pkg.tar.zst";
      sha256 = "e3e5d4226bb7d213a6baddb997bf679a2b1106d95b5c2845b79bf8df1c3ef5fe";
    }
    {
      repo = "core";
      file = "kmod-34.4-1-x86_64.pkg.tar.zst";
      sha256 = "f1d909a336480a198b679733c83a59d2aebcfe29e6b4c91687caa50e11a894f7";
    }
    {
      repo = "core";
      file = "krb5-1.22.2-2-x86_64.pkg.tar.zst";
      sha256 = "a546d2cc6a223de9ff1d06793c68c183844df54fc8cf5ef46babdc1bc47c7a9f";
    }
    {
      repo = "core";
      file = "leancrypto-1.9.1-1-x86_64.pkg.tar.zst";
      sha256 = "0494b72775287ab8a9f87dbb9a579cdde1e39fbb855e9040cf7bae793f04339f";
    }
    {
      repo = "core";
      file = "libarchive-3.8.11-2-x86_64.pkg.tar.zst";
      sha256 = "247efd1d162e80564c6a9cd9e6722bb2154129db15bcff2947c64fe35daa42f8";
    }
    {
      repo = "core";
      file = "libasan-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "7f6c602ea97c01b67cf8261b87afa1a47c1eb383ded769aaef71475e781defdc";
    }
    {
      repo = "core";
      file = "libassuan-3.0.0-1-x86_64.pkg.tar.zst";
      sha256 = "1843d675b324c9d549f3413dcbe653ec86876ac2898fc94423926ed30eab25a1";
    }
    {
      repo = "core";
      file = "libatomic-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "920cfea3dcac82e3d7c8ebbf64dfe341821c1118277d55b6c1e96035cd943656";
    }
    {
      repo = "core";
      file = "libbpf-1.8.0-1-x86_64.pkg.tar.zst";
      sha256 = "3f14dc1512ca84ceffdf73f5019313c3c0afc462ed6cc4a150d06963509bad4c";
    }
    {
      repo = "core";
      file = "libcap-2.78-1-x86_64.pkg.tar.zst";
      sha256 = "3e984fe1d323b1c5a5fc60fef005776a4882fbca913d6fe3c41ad11128929ed1";
    }
    {
      repo = "core";
      file = "libcap-ng-0.9.6-1-x86_64.pkg.tar.zst";
      sha256 = "05b0a8356f898e251845b2e5ffa5966be21ca85f3eaaf5aeb8a9e8df4148ba5c";
    }
    {
      repo = "core";
      file = "libedit-20260512_3.1-1-x86_64.pkg.tar.zst";
      sha256 = "70cb736e4fdee330cd0dfab45875f6ea378ae819958dd15748c300b8d7285b42";
    }
    {
      repo = "core";
      file = "libelf-0.197-1-x86_64.pkg.tar.zst";
      sha256 = "f8341a1e281ffd294d81891c95dfcd7cbcf9b5527b160d4b54848ec79a19abc1";
    }
    {
      repo = "core";
      file = "libevent-2.1.13-3-x86_64.pkg.tar.zst";
      sha256 = "23d4c0165431fd26ae4b58f0799c1ae184e8cbac12407aee060256f49d2ded3c";
    }
    {
      repo = "core";
      file = "libffi-3.8.1-1-x86_64.pkg.tar.zst";
      sha256 = "de2b807b473eea794d465a971e010ffac62fe9e779e95afd5d0dba97210b803d";
    }
    {
      repo = "core";
      file = "libgcc-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "7367dad49fc3229bde804816d412ab77306d433b1f92e4126b8b3ba3502c67d6";
    }
    {
      repo = "core";
      file = "libgcrypt-1.12.4-1-x86_64.pkg.tar.zst";
      sha256 = "25ca27f53e0862e706b325d05893e43585be2bb0a0a4a750b8faa6e0e253e136";
    }
    {
      repo = "core";
      file = "libgfortran-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "0b40387c87793ed7b72fc3138c6877630ed66d8b5f841e436f4372a6405663e6";
    }
    {
      repo = "core";
      file = "libgomp-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "ffad807ed2ea36a29fe6da70dd77a6c476f1a1d5357cbec0b2481dbc84f303f4";
    }
    {
      repo = "core";
      file = "libgpg-error-1.61-1-x86_64.pkg.tar.zst";
      sha256 = "7d5a5b39f588b275558f5e13bd792bff84cf89abb6d48e3e494d6c30e8ea9ca4";
    }
    {
      repo = "core";
      file = "libhwasan-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "299ad02f954643c8b0fb919b0d545ebba34816f0facc673399f79252b33ec018";
    }
    {
      repo = "core";
      file = "libidn2-2.3.8-1-x86_64.pkg.tar.zst";
      sha256 = "1749bdd4c395913df18c57fdd42820d3de88738b7163b7aa254d13e3da7b1d9d";
    }
    {
      repo = "core";
      file = "libksba-1.8.1-1-x86_64.pkg.tar.zst";
      sha256 = "6aa88da7314b620af39ae619625b6ffac55f347c1a977cec3c4a0e4bc6f6a79d";
    }
    {
      repo = "core";
      file = "libldap-2.7.2-3-x86_64.pkg.tar.zst";
      sha256 = "645c593527caeb6cb5b3505c9a62f6b1725f250d7dec5f9db105b02dfcf0c899";
    }
    {
      repo = "core";
      file = "liblsan-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "11b69f544a6f3d1c58d5612ebc336837e76567f2413b96900a6eb33d5de06e21";
    }
    {
      repo = "core";
      file = "libmakepkg-dropins-20-2-any.pkg.tar.zst";
      sha256 = "78c4e32d3140d11d2fd7d1bac6bcfdbdd34d3b59b56620f987fd28fd4334648e";
    }
    {
      repo = "core";
      file = "libmnl-1.0.5-2-x86_64.pkg.tar.zst";
      sha256 = "1ee554fe2637bbee1da61f0bdbd3f9d1dd89ddbb9809cd5ef012540a748ff4a0";
    }
    {
      repo = "core";
      file = "libnetfilter_conntrack-1.1.1-1-x86_64.pkg.tar.zst";
      sha256 = "9315ab4571be5d9764367f2e3d56004a127a7dfe6fbbfb1850c05efb674a8bdb";
    }
    {
      repo = "core";
      file = "libnfnetlink-1.0.2-2-x86_64.pkg.tar.zst";
      sha256 = "b06f0d8f2723ac33155bf4f584d88906c5be68d3c3c8b4f3f0694a5874672727";
    }
    {
      repo = "core";
      file = "libnftnl-1.3.2-1-x86_64.pkg.tar.zst";
      sha256 = "99114ae2579be7e4cdd553209394572c75751e3af9a3581d742f59a558f08620";
    }
    {
      repo = "core";
      file = "libnghttp2-1.71.0-1-x86_64.pkg.tar.zst";
      sha256 = "7eb61dcea3be052396ad596f546ff036802a62471e9b940f99764cae1acf31bd";
    }
    {
      repo = "core";
      file = "libnghttp3-1.19.0-1-x86_64.pkg.tar.zst";
      sha256 = "76f4c2d5059ee5f39ffa737108207b1156ab49d57d9c7e567d0a02d7dd9c2978";
    }
    {
      repo = "core";
      file = "libngtcp2-1.26.0-2-x86_64.pkg.tar.zst";
      sha256 = "6edf5055a2b8cd8229c5a9179e222986e5f515a56a029d9660ac4ceff062e4c5";
    }
    {
      repo = "core";
      file = "libnl-3.12.0-1-x86_64.pkg.tar.zst";
      sha256 = "531827dac4f6d3de9a7e4c8c31f3243bf484b39c41648178c18dc027566b1bb4";
    }
    {
      repo = "core";
      file = "libnsl-2.0.1-2-x86_64.pkg.tar.zst";
      sha256 = "4ba7b85b42fbda5a1f07e15b8f91c60faa4c5f9168cc27d49fcd20e3a3be8bd8";
    }
    {
      repo = "core";
      file = "libobjc-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "b56770fbd0167ed14159744e3f18e220684f5acf65241b5110808ec49bdbffd6";
    }
    {
      repo = "core";
      file = "libp11-kit-0.26.6-1-x86_64.pkg.tar.zst";
      sha256 = "d7aeee5e9f20e0af6d682c853ab9cf8fdc60f1140b222e23dc03be8e26e70669";
    }
    {
      repo = "core";
      file = "libpcap-1.11.0-1-x86_64.pkg.tar.zst";
      sha256 = "ed40e51f84882865d254571015a8ad403bf9c0ec743cf454e8223199de34580d";
    }
    {
      repo = "core";
      file = "libpsl-0.21.5-2-x86_64.pkg.tar.zst";
      sha256 = "e07925c2487bd7deffdd57808b19561e80a4cb25a33e51dbd94efb673bc81944";
    }
    {
      repo = "core";
      file = "libquadmath-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "c6db8f6c787601f17fa812f2270f4e53fad1426fa9e372ab2e1a881c1368cee3";
    }
    {
      repo = "core";
      file = "libsasl-2.1.28-6-x86_64.pkg.tar.zst";
      sha256 = "9b75f4798f35f6fb41a581a0903df8d275953ad8be417495ca2fa21f83dff1af";
    }
    {
      repo = "core";
      file = "libseccomp-2.6.2-1-x86_64.pkg.tar.zst";
      sha256 = "c9d02d05cdb05cf10096dda3ebaabcf0c7a63bef360886a50427e7fea9ecb3e8";
    }
    {
      repo = "core";
      file = "libsecret-0.21.8.2-1-x86_64.pkg.tar.zst";
      sha256 = "311a982a109a3814ebc8f467215f9c92660b85833e1c65b6da16ba21d6f406ad";
    }
    {
      repo = "core";
      file = "libssh2-1.11.1-8-x86_64.pkg.tar.zst";
      sha256 = "bffde249160fa014b6adb2ee46babb1978d3188d51e24a4de0d83689d7c1887f";
    }
    {
      repo = "core";
      file = "libstdc++-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "15dc6bd2f3a2ee17fcd79a14325e9e0037722a592b2bdc55e1665d92112eaa51";
    }
    {
      repo = "extra";
      file = "libsysprof-capture-51.0-1-x86_64.pkg.tar.zst";
      sha256 = "4076158a6db4137615c241a7019309f8be3ceab9e5f91291385c4fb41a7c2921";
    }
    {
      repo = "core";
      file = "libtasn1-4.21.0-1-x86_64.pkg.tar.zst";
      sha256 = "00e50489d3c00951380d578cf89ebd7d7a38d97269e7ca9ccc9cde146f1e21da";
    }
    {
      repo = "core";
      file = "libtirpc-1.3.8-1-x86_64.pkg.tar.zst";
      sha256 = "4861eac60e6daffdf02366a09fc559ffe456e987410362793cd7faf91be22b30";
    }
    {
      repo = "core";
      file = "libtsan-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "8dd48336bb11dd0d15b9f5d0560166838802b21e3d279db25d6da96df19e0437";
    }
    {
      repo = "core";
      file = "libubsan-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "eba85316fdf63265285624baa22724fbb93e15901696f99d2c2cbde2162ad71d";
    }
    {
      repo = "core";
      file = "libunistring-1.4.2-1-x86_64.pkg.tar.zst";
      sha256 = "582625bc02e710b587f4ed319e5c7ad29fd5d4d424b6384f125fc094f07ce590";
    }
    {
      repo = "core";
      file = "libusb-1.0.30-1-x86_64.pkg.tar.zst";
      sha256 = "8b75816afbb316dc92110d9ac542df3e20d9550fe949a1a1402b25366c0a2c6d";
    }
    {
      repo = "core";
      file = "libverto-0.3.2-6-x86_64.pkg.tar.zst";
      sha256 = "d0965b1b256e330e300c2bc3c699afa24f2d800dc476541039d452b606309496";
    }
    {
      repo = "core";
      file = "libxcrypt-4.5.2-1-x86_64.pkg.tar.zst";
      sha256 = "7d324b88963786491391468203701efd2c812798a9c3fbcc4ff8a4ddb2d9f276";
    }
    {
      repo = "core";
      file = "libxml2-2.15.4-1-x86_64.pkg.tar.zst";
      sha256 = "a6b5c30f51a7ca7c85348de8e83280e6825a8f3e193cc6916ecd8e695d4a24bb";
    }
    {
      repo = "core";
      file = "licenses-20240728-1-any.pkg.tar.zst";
      sha256 = "47e9f4ad914da21f6326cc4eb84a788043523191f80d8e661b936b25d7fa1879";
    }
    {
      repo = "core";
      file = "linux-7.3.6.arch1-2-x86_64.pkg.tar.zst";
      sha256 = "017990b5a354bb5955b9d9440e1686c4abac14d70f2b338622fb862eaef2df20";
    }
    {
      repo = "core";
      file = "linux-api-headers-7.3-1-x86_64.pkg.tar.zst";
      sha256 = "a5a6f5fc8922ef454c54e65e321906183e6606acaadaf416896dcbc44f2194ed";
    }
    {
      repo = "extra";
      file = "lmdb-0.9.35-1-x86_64.pkg.tar.zst";
      sha256 = "50ae8083860e1ffadf4fab3c173a043fd97be41f5ceda7d2e77c528cd84d2386";
    }
    {
      repo = "core";
      file = "lz4-1:1.11.1-1-x86_64.pkg.tar.zst";
      sha256 = "38ba71e406d8aae5bf90423959163e7a60933a0c0a540e84f32fdee02ca769e3";
    }
    {
      repo = "core";
      file = "mkinitcpio-42.2-1-any.pkg.tar.zst";
      sha256 = "7c412bc5f45a145e11794d85d0c7945f038452a29655af4d4d433db1ae9db972";
    }
    {
      repo = "core";
      file = "mkinitcpio-busybox-1.36.1-1-x86_64.pkg.tar.zst";
      sha256 = "573182e5dc39f49146d73e201bb2193372cc514e3a0fd09128205717a4fb558d";
    }
    {
      repo = "core";
      file = "mpfr-4.2.2-1-x86_64.pkg.tar.zst";
      sha256 = "e765082b2c3260550887ccf34f6f0d24289fc5ca8c0949eb5c2e9937272ea80f";
    }
    {
      repo = "core";
      file = "ncurses-6.6-2-x86_64.pkg.tar.zst";
      sha256 = "9b80390fd681121443a45a51b74e2e2ade245ce22af8769915d63165b727e27c";
    }
    {
      repo = "core";
      file = "nettle-4.0-1-x86_64.pkg.tar.zst";
      sha256 = "679138a8405ca383aba7836d54fdc282db9394b7dc23c097b8965f70119adf13";
    }
    {
      repo = "extra";
      file = "nftables-1:1.1.7-3-x86_64.pkg.tar.zst";
      sha256 = "5a25cfdb19c370d01cfe81ce8c1e2e1fa9a2e05d51d1417578e8c425893a5b29";
    }
    {
      repo = "core";
      file = "npth-1.8-1-x86_64.pkg.tar.zst";
      sha256 = "2f045edab9f7fd2c04667c5ba7f70c47da7b6fcfe87a99a857ab7ef5a12f39b4";
    }
    {
      repo = "core";
      file = "openssh-10.6p2-1-x86_64.pkg.tar.zst";
      sha256 = "0031b2ae2d65211c8f85f0212277b420f8aa1e051e817de6b86cbfe3da016106";
    }
    {
      repo = "core";
      file = "openssl-4.1.0-1-x86_64.pkg.tar.zst";
      sha256 = "424dd78c9225ffdc45d9862694a1bad83a404b73585cc1a7e6f78e1ef0eadfd4";
    }
    {
      repo = "core";
      file = "openssl-3-3.5.9-2-x86_64.pkg.tar.zst";
      sha256 = "55dd3d5f196e0f43c723cdcab77d9398303b0cb753d2e42826c93f8941a330f0";
    }
    {
      repo = "core";
      file = "p11-kit-0.26.6-1-x86_64.pkg.tar.zst";
      sha256 = "64c16ca1b6eba940050eb774f9a69baaa739bb034d31b083bf1472e299b3081e";
    }
    {
      repo = "core";
      file = "pacman-7.1.0.r9.g54d9411-4-x86_64.pkg.tar.zst";
      sha256 = "e7b847d2989de38ec17ce9e2ca2a7b585ca61604dda0c73bc285b44005b234b1";
    }
    {
      repo = "core";
      file = "pacman-mirrorlist-20260610-1-any.pkg.tar.zst";
      sha256 = "f6008b33d950a4e4eb5930fe3852cceb0fe1fa5fdaff36125583201531fe4ae9";
    }
    {
      repo = "core";
      file = "pam-1.7.3-1-x86_64.pkg.tar.zst";
      sha256 = "78edd987656671b1995412b60ac1a1ae92f7110a14ea3722c2ef3a81e928d7fb";
    }
    {
      repo = "core";
      file = "pambase-20260616-1-any.pkg.tar.zst";
      sha256 = "306265b486e3f7d2854d583202409cdd90f131368c92aa56f845822a5d2bbf65";
    }
    {
      repo = "core";
      file = "pciutils-3.15.0-1-x86_64.pkg.tar.zst";
      sha256 = "994429cef5db515b020bc5125faab04a441677837ebc16f03da53aecca213915";
    }
    {
      repo = "core";
      file = "pcre2-10.49-1-x86_64.pkg.tar.zst";
      sha256 = "e37f4152ff869a6ba050ad08307d7b6b474f4d48cbe0c6ccc01ce9118a774dbf";
    }
    {
      repo = "core";
      file = "pinentry-1.3.3-1-x86_64.pkg.tar.zst";
      sha256 = "16dfcc18fc60f8c654687970a9b7253ce17a987c44119fe2ee37c760460fc557";
    }
    {
      repo = "core";
      file = "popt-1.19-2-x86_64.pkg.tar.zst";
      sha256 = "877635962b604efa79409c3d423f4fdffc4868776af3e0e804cc94a0b57ca151";
    }
    {
      repo = "core";
      file = "procps-ng-4.0.7-1-x86_64.pkg.tar.zst";
      sha256 = "7a0b17ee89ad1a04f7c6c86be69c9c816ac2c14da9648dfdefb7ccf4b22c14d3";
    }
    {
      repo = "core";
      file = "psmisc-23.7-2-x86_64.pkg.tar.zst";
      sha256 = "b6722605ae0f2912d7498e87839c702275bfd9280b076e92e80474a847561bd4";
    }
    {
      repo = "core";
      file = "readline-8.3.6-1-x86_64.pkg.tar.zst";
      sha256 = "016b2aeebfbe9dfb89283c52bb49487d95ea23a875d477da42d000a793613020";
    }
    {
      repo = "core";
      file = "sed-4.10-2-x86_64.pkg.tar.zst";
      sha256 = "90733f34fe5791b554b935998df858350bcea53061257dba06829ce3533f8e01";
    }
    {
      repo = "core";
      file = "shadow-4.20.4.arch1-1-x86_64.pkg.tar.zst";
      sha256 = "2825d6c16518be046d461a651deee36ab895c683359a9dacc5dd1507714ddd4e";
    }
    {
      repo = "core";
      file = "sqlite-3.54.1-1-x86_64.pkg.tar.zst";
      sha256 = "d2584b4d8455bffe0f6acee34837f416248e624578ead28fe5b24d7ce94d1073";
    }
    {
      repo = "core";
      file = "sudo-1.9.17.p2-7-x86_64.pkg.tar.zst";
      sha256 = "62ab2b3292fa45bc2b7ab2ffacb9971c7f42ca384226e9bb49a87a5fcaf7625c";
    }
    {
      repo = "core";
      file = "systemd-262.2-1-x86_64.pkg.tar.zst";
      sha256 = "38a9c2d5e4f5db9bbb2c58d274de973d6637c87eba81c19c7a1b4fb1aca0b513";
    }
    {
      repo = "core";
      file = "systemd-libs-262.2-1-x86_64.pkg.tar.zst";
      sha256 = "82c6dd9412435fd1df971419554fd1c156cf0dca541cf1d34a7b0017cbf264d3";
    }
    {
      repo = "core";
      file = "systemd-sysvcompat-262.2-1-x86_64.pkg.tar.zst";
      sha256 = "50eb1cd7fb930a5d56de36f5214eeefd9bd70e562d956a1fa68ae235e5c530ef";
    }
    {
      repo = "core";
      file = "tar-1.35-5-x86_64.pkg.tar.zst";
      sha256 = "e8a3baa1b4bd754442f92c1c25794b9225700f931e1d2c175bb2e7d9a28725e7";
    }
    {
      repo = "core";
      file = "tpm2-tss-4.2.2s-2-x86_64.pkg.tar.zst";
      sha256 = "04bae6177ed83b204bc4ff1e054b25eea8e820ac619809dcdaf67d97cff0e82a";
    }
    {
      repo = "core";
      file = "tzdata-2026f-1-x86_64.pkg.tar.zst";
      sha256 = "01436856cacfbac7eb539a25a91570f6c6a806d3bd2bfb2bcdf79e8bc49af5f4";
    }
    {
      repo = "core";
      file = "util-linux-2.42.4-1-x86_64.pkg.tar.zst";
      sha256 = "95b7096bf4b45274645f6bb96f5b5508af6ea80e5fccba29244abaa53a341962";
    }
    {
      repo = "core";
      file = "util-linux-libs-2.42.4-1-x86_64.pkg.tar.zst";
      sha256 = "56075bc7da9be4470da36a040195f98aac0afbc1edcc7e4f27e6d267dcaf9f37";
    }
    {
      repo = "core";
      file = "xz-5.8.4-1-x86_64.pkg.tar.zst";
      sha256 = "89b8e777c8f7a39413e1b223d4c212caec6ddd9470b3d1ea1d5161bcc6215c04";
    }
    {
      repo = "core";
      file = "zlib-1:1.4-1-x86_64.pkg.tar.zst";
      sha256 = "a56796509f9b9e953e31b2fbeef5ae6bb61bff7e3e84cde3f4184581e9eb810c";
    }
    {
      repo = "core";
      file = "zstd-1.6.0-1-x86_64.pkg.tar.zst";
      sha256 = "db992d0d45957537d9839328060eea985cb30981622f3f9f71b70092ec203b7e";
    }
  ];
  nix = [
    {
      repo = "core";
      file = "acl-2.4.0-1-x86_64.pkg.tar.zst";
      sha256 = "dca9ec50cf51243b86a67367a55e78b1851d31240b1edaf9c011f8511765d999";
    }
    {
      repo = "core";
      file = "attr-2.6.0-1-x86_64.pkg.tar.zst";
      sha256 = "0db32b421f67000950f7b55b531291ce8c13985c5444425b22dce94d485daed1";
    }
    {
      repo = "core";
      file = "audit-4.2.1-1-x86_64.pkg.tar.zst";
      sha256 = "6b2f7e400336d05bf9a4b1b65015e4a7ac3a3842fbc67790913f9748513b964e";
    }
    {
      repo = "extra";
      file = "aws-c-auth-1.0.0-1-x86_64.pkg.tar.zst";
      sha256 = "32098be806131c7f61d8e82812aa1e0b10071cec94599cae35a8c7d677721866";
    }
    {
      repo = "extra";
      file = "aws-c-cal-1.0.0-2-x86_64.pkg.tar.zst";
      sha256 = "522a7ecdacc1e6cd4f5440635480c9cfffe4987ec9ca3b0a48f24bf6fe9f8865";
    }
    {
      repo = "extra";
      file = "aws-c-common-1.0.2-1-x86_64.pkg.tar.zst";
      sha256 = "7649bf983a9b612016812985b8c727a8550447f2b751a94c7f1e9899d86400e2";
    }
    {
      repo = "extra";
      file = "aws-c-compression-1.0.0-1-x86_64.pkg.tar.zst";
      sha256 = "a8fe4b2fd3aec2f0f565696edda0f0b1af7bd7826c666455ac6e00711b18ec75";
    }
    {
      repo = "extra";
      file = "aws-c-event-stream-1.0.0-1-x86_64.pkg.tar.zst";
      sha256 = "55ad8b4e9c0f6e3c405423fd10bcdc8ac9cdb2502456a95c188f75b86faec186";
    }
    {
      repo = "extra";
      file = "aws-c-http-1.0.0-1-x86_64.pkg.tar.zst";
      sha256 = "152f63147761260f137bc62c9019e340dc13c8cbafc0f3909ccca27e5d4b0867";
    }
    {
      repo = "extra";
      file = "aws-c-io-1.0.0-1-x86_64.pkg.tar.zst";
      sha256 = "f8cdc67e2b5a918944ff32d7b5047b6f3363bc1abca72b313b56ae4fb81260ea";
    }
    {
      repo = "extra";
      file = "aws-c-mqtt-1.0.0-1-x86_64.pkg.tar.zst";
      sha256 = "d91ae415c773aa2dfc0f9cb115a09cb0f556e1e9284dd62a83d0ebbfb6da05a7";
    }
    {
      repo = "extra";
      file = "aws-c-s3-1.3.0-1-x86_64.pkg.tar.zst";
      sha256 = "b54f885fca917bfc53433fb826c4ac1e2e03d4e3039a32d799e216c5bf2fe360";
    }
    {
      repo = "extra";
      file = "aws-c-sdkutils-1.0.0-1-x86_64.pkg.tar.zst";
      sha256 = "a801fa4acb2ae8231aa736c7c3504269008e394617c28d6d88630fa0c6eff8a2";
    }
    {
      repo = "extra";
      file = "aws-checksums-1.0.1-1-x86_64.pkg.tar.zst";
      sha256 = "46acc4295ffdbe964e43b074a483d0460ac6cdcf4d50429eef28332225a5d972";
    }
    {
      repo = "extra";
      file = "aws-crt-cpp-0.43.8-1-x86_64.pkg.tar.zst";
      sha256 = "bcd92f606f16173809bc84d0f94fb9d8129386adfbfd774d1ebf201cd7f3202c";
    }
    {
      repo = "core";
      file = "bash-5.3.20-1-x86_64.pkg.tar.zst";
      sha256 = "73a67dc509ed4a6dd64e4c7eca2895643f48083940f49431782ce78c4d4619e1";
    }
    {
      repo = "extra";
      file = "boost-libs-1.92.0-2-x86_64.pkg.tar.zst";
      sha256 = "17ff6bb952bc2432680b050feac2ae61c1aec83110b80dd5a7f01c60cdafd14a";
    }
    {
      repo = "core";
      file = "brotli-1.2.1-1-x86_64.pkg.tar.zst";
      sha256 = "dff80818057da76e93c90045f7d9eef0469c35caa03b153cae02ba47bd3c4db2";
    }
    {
      repo = "core";
      file = "bzip2-1.0.8-6-x86_64.pkg.tar.zst";
      sha256 = "8779003d659c441b952095c19907603a738c1366f25cc51be3fd139fa4e95748";
    }
    {
      repo = "core";
      file = "ca-certificates-20240618-1-any.pkg.tar.zst";
      sha256 = "982005bd5ecc998c05f561b57bb58b4457407779727e3c3d59e926d34a8b0712";
    }
    {
      repo = "core";
      file = "ca-certificates-mozilla-3.134-1-x86_64.pkg.tar.zst";
      sha256 = "21665aaa2a4d08b7d0cab6aaf014748c05bde1871dd6caa0686995a81264623b";
    }
    {
      repo = "core";
      file = "ca-certificates-utils-20240618-1-any.pkg.tar.zst";
      sha256 = "aabd5b2b7030716ccdd465d607e734e851fe4a01adf8293a3968fe22eb89ce9b";
    }
    {
      repo = "core";
      file = "coreutils-9.12-3-x86_64.pkg.tar.zst";
      sha256 = "cc26997b36bff4a8e175f7daaf060551b74cc6332e034fa1e4267f988b934ed3";
    }
    {
      repo = "core";
      file = "curl-8.23.0-2-x86_64.pkg.tar.zst";
      sha256 = "4d2bbf66b26c6dc7236e505c9d80644d3da6a28473c690365324edf276a68775";
    }
    {
      repo = "core";
      file = "e2fsprogs-1.47.4-1-x86_64.pkg.tar.zst";
      sha256 = "a78971bbbe0ae89d15a0cbbc952e64462edc5a6f991c1bb9cefd0539ca548bd4";
    }
    {
      repo = "extra";
      file = "editline-2.1.0-1-x86_64.pkg.tar.zst";
      sha256 = "2ff2eda290f697af4ce7f66414b9bc4364d0f75d420964629d2342e7f16612a7";
    }
    {
      repo = "core";
      file = "filesystem-2025.10.12-1-any.pkg.tar.zst";
      sha256 = "6b6c3fee7432204840d3b6afc9bc1a68c28f591a47fb220071715c40cca956df";
    }
    {
      repo = "core";
      file = "findutils-4.11.0-1-x86_64.pkg.tar.zst";
      sha256 = "76ac56a7f03039d163306701e5c02777b9b7170ad5388e66e46c363dd2792edf";
    }
    {
      repo = "core";
      file = "gc-8.2.12-1-x86_64.pkg.tar.zst";
      sha256 = "f81f6053b8986150529ad125827f00cc8f7652f827cea34fe3f0e97ce078434e";
    }
    {
      repo = "core";
      file = "gcc-libs-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "dbeca7c4844e3112de98ba95f7c2b2618f4dd2b9c693c34076b7ba51ddf4611e";
    }
    {
      repo = "core";
      file = "gdbm-1.26-2-x86_64.pkg.tar.zst";
      sha256 = "7bb8768fc7f617c580ae4c7902aed5413984a8374915da42beeecbb085c2a29e";
    }
    {
      repo = "core";
      file = "glibc-2.44+r78+gfcfb867c58ab-1-x86_64.pkg.tar.zst";
      sha256 = "b6db2293b5c5dde6e0fe2c7e1f916b01a2dd3775f089640d8f8aa7c891057ae0";
    }
    {
      repo = "core";
      file = "gmp-6.3.0-3-x86_64.pkg.tar.zst";
      sha256 = "2969061e117d2a8c19d89427b0b88e1c956a6269bc0602087d41aecd15097064";
    }
    {
      repo = "core";
      file = "gnutls-3.8.14-1-x86_64.pkg.tar.zst";
      sha256 = "2afa42b2de696940f51663982ffb77e45e5a9297ef1f426f737bcc12d015766b";
    }
    {
      repo = "extra";
      file = "hwloc-2.16.0-1-x86_64.pkg.tar.zst";
      sha256 = "0d68569cc2ed2f6a5f69f0acc560df40446c54be18c6794d188231c5ddae7dbb";
    }
    {
      repo = "core";
      file = "iana-etc-20260617-1-any.pkg.tar.zst";
      sha256 = "f451da19de46e77177d959239e03b6ee837c93966ac72ca0b80a1e9a32abeb67";
    }
    {
      repo = "core";
      file = "icu-78.3-1-x86_64.pkg.tar.zst";
      sha256 = "118fe41efa6c550f3fe67893946dcea2c6cbb5272299a6ddf4160fb17f3e4bb0";
    }
    {
      repo = "core";
      file = "keyutils-1.6.3-4-x86_64.pkg.tar.zst";
      sha256 = "e3e5d4226bb7d213a6baddb997bf679a2b1106d95b5c2845b79bf8df1c3ef5fe";
    }
    {
      repo = "core";
      file = "krb5-1.22.2-2-x86_64.pkg.tar.zst";
      sha256 = "a546d2cc6a223de9ff1d06793c68c183844df54fc8cf5ef46babdc1bc47c7a9f";
    }
    {
      repo = "core";
      file = "leancrypto-1.9.1-1-x86_64.pkg.tar.zst";
      sha256 = "0494b72775287ab8a9f87dbb9a579cdde1e39fbb855e9040cf7bae793f04339f";
    }
    {
      repo = "core";
      file = "libarchive-3.8.11-2-x86_64.pkg.tar.zst";
      sha256 = "247efd1d162e80564c6a9cd9e6722bb2154129db15bcff2947c64fe35daa42f8";
    }
    {
      repo = "core";
      file = "libasan-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "7f6c602ea97c01b67cf8261b87afa1a47c1eb383ded769aaef71475e781defdc";
    }
    {
      repo = "core";
      file = "libatomic-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "920cfea3dcac82e3d7c8ebbf64dfe341821c1118277d55b6c1e96035cd943656";
    }
    {
      repo = "extra";
      file = "libblake3-1.8.7-1-x86_64.pkg.tar.zst";
      sha256 = "1092d411d22cdd2f2c6b611f73086e29732cb441abbe1a0235ebff422ab37a3b";
    }
    {
      repo = "core";
      file = "libcap-2.78-1-x86_64.pkg.tar.zst";
      sha256 = "3e984fe1d323b1c5a5fc60fef005776a4882fbca913d6fe3c41ad11128929ed1";
    }
    {
      repo = "core";
      file = "libcap-ng-0.9.6-1-x86_64.pkg.tar.zst";
      sha256 = "05b0a8356f898e251845b2e5ffa5966be21ca85f3eaaf5aeb8a9e8df4148ba5c";
    }
    {
      repo = "extra";
      file = "libcpuid-0.8.2-1-x86_64.pkg.tar.zst";
      sha256 = "5f2ad09560e1898f00e9963d15a0efb828285cc071bee961176a8f798a960b12";
    }
    {
      repo = "core";
      file = "libevent-2.1.13-3-x86_64.pkg.tar.zst";
      sha256 = "23d4c0165431fd26ae4b58f0799c1ae184e8cbac12407aee060256f49d2ded3c";
    }
    {
      repo = "core";
      file = "libffi-3.8.1-1-x86_64.pkg.tar.zst";
      sha256 = "de2b807b473eea794d465a971e010ffac62fe9e779e95afd5d0dba97210b803d";
    }
    {
      repo = "core";
      file = "libgcc-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "7367dad49fc3229bde804816d412ab77306d433b1f92e4126b8b3ba3502c67d6";
    }
    {
      repo = "core";
      file = "libgcrypt-1.12.4-1-x86_64.pkg.tar.zst";
      sha256 = "25ca27f53e0862e706b325d05893e43585be2bb0a0a4a750b8faa6e0e253e136";
    }
    {
      repo = "core";
      file = "libgfortran-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "0b40387c87793ed7b72fc3138c6877630ed66d8b5f841e436f4372a6405663e6";
    }
    {
      repo = "extra";
      file = "libgit2-1:1.9.7-2-x86_64.pkg.tar.zst";
      sha256 = "24f4792756a139075750df9395c0d0486f4755fc8b434fcf8f4b99bb79b13634";
    }
    {
      repo = "core";
      file = "libgomp-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "ffad807ed2ea36a29fe6da70dd77a6c476f1a1d5357cbec0b2481dbc84f303f4";
    }
    {
      repo = "core";
      file = "libgpg-error-1.61-1-x86_64.pkg.tar.zst";
      sha256 = "7d5a5b39f588b275558f5e13bd792bff84cf89abb6d48e3e494d6c30e8ea9ca4";
    }
    {
      repo = "core";
      file = "libhwasan-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "299ad02f954643c8b0fb919b0d545ebba34816f0facc673399f79252b33ec018";
    }
    {
      repo = "core";
      file = "libidn2-2.3.8-1-x86_64.pkg.tar.zst";
      sha256 = "1749bdd4c395913df18c57fdd42820d3de88738b7163b7aa254d13e3da7b1d9d";
    }
    {
      repo = "core";
      file = "libldap-2.7.2-3-x86_64.pkg.tar.zst";
      sha256 = "645c593527caeb6cb5b3505c9a62f6b1725f250d7dec5f9db105b02dfcf0c899";
    }
    {
      repo = "core";
      file = "liblsan-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "11b69f544a6f3d1c58d5612ebc336837e76567f2413b96900a6eb33d5de06e21";
    }
    {
      repo = "extra";
      file = "libmd-1.3.0-1-x86_64.pkg.tar.zst";
      sha256 = "54147206639feaec7559f284e1094dd12523eb9bbec0ec877f99af87eedf123c";
    }
    {
      repo = "core";
      file = "libnghttp2-1.71.0-1-x86_64.pkg.tar.zst";
      sha256 = "7eb61dcea3be052396ad596f546ff036802a62471e9b940f99764cae1acf31bd";
    }
    {
      repo = "core";
      file = "libnghttp3-1.19.0-1-x86_64.pkg.tar.zst";
      sha256 = "76f4c2d5059ee5f39ffa737108207b1156ab49d57d9c7e567d0a02d7dd9c2978";
    }
    {
      repo = "core";
      file = "libngtcp2-1.26.0-2-x86_64.pkg.tar.zst";
      sha256 = "6edf5055a2b8cd8229c5a9179e222986e5f515a56a029d9660ac4ceff062e4c5";
    }
    {
      repo = "core";
      file = "libnsl-2.0.1-2-x86_64.pkg.tar.zst";
      sha256 = "4ba7b85b42fbda5a1f07e15b8f91c60faa4c5f9168cc27d49fcd20e3a3be8bd8";
    }
    {
      repo = "core";
      file = "libobjc-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "b56770fbd0167ed14159744e3f18e220684f5acf65241b5110808ec49bdbffd6";
    }
    {
      repo = "core";
      file = "libp11-kit-0.26.6-1-x86_64.pkg.tar.zst";
      sha256 = "d7aeee5e9f20e0af6d682c853ab9cf8fdc60f1140b222e23dc03be8e26e70669";
    }
    {
      repo = "extra";
      file = "libpciaccess-0.19-1-x86_64.pkg.tar.zst";
      sha256 = "ef533895e7688da61749bee185103435dbe635d9773d092fb0516e132817e39f";
    }
    {
      repo = "core";
      file = "libpsl-0.21.5-2-x86_64.pkg.tar.zst";
      sha256 = "e07925c2487bd7deffdd57808b19561e80a4cb25a33e51dbd94efb673bc81944";
    }
    {
      repo = "core";
      file = "libquadmath-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "c6db8f6c787601f17fa812f2270f4e53fad1426fa9e372ab2e1a881c1368cee3";
    }
    {
      repo = "core";
      file = "libsasl-2.1.28-6-x86_64.pkg.tar.zst";
      sha256 = "9b75f4798f35f6fb41a581a0903df8d275953ad8be417495ca2fa21f83dff1af";
    }
    {
      repo = "core";
      file = "libseccomp-2.6.2-1-x86_64.pkg.tar.zst";
      sha256 = "c9d02d05cdb05cf10096dda3ebaabcf0c7a63bef360886a50427e7fea9ecb3e8";
    }
    {
      repo = "extra";
      file = "libsodium-1.0.22-1-x86_64.pkg.tar.zst";
      sha256 = "fc0440c108fff0341f3cb7b4ee38f5a9406b45d9315205ce999e1b147b52f972";
    }
    {
      repo = "core";
      file = "libssh2-1.11.1-8-x86_64.pkg.tar.zst";
      sha256 = "bffde249160fa014b6adb2ee46babb1978d3188d51e24a4de0d83689d7c1887f";
    }
    {
      repo = "core";
      file = "libstdc++-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "15dc6bd2f3a2ee17fcd79a14325e9e0037722a592b2bdc55e1665d92112eaa51";
    }
    {
      repo = "core";
      file = "libtasn1-4.21.0-1-x86_64.pkg.tar.zst";
      sha256 = "00e50489d3c00951380d578cf89ebd7d7a38d97269e7ca9ccc9cde146f1e21da";
    }
    {
      repo = "core";
      file = "libtirpc-1.3.8-1-x86_64.pkg.tar.zst";
      sha256 = "4861eac60e6daffdf02366a09fc559ffe456e987410362793cd7faf91be22b30";
    }
    {
      repo = "core";
      file = "libtsan-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "8dd48336bb11dd0d15b9f5d0560166838802b21e3d279db25d6da96df19e0437";
    }
    {
      repo = "core";
      file = "libubsan-16.2.1+r23+gd564253eb6c8-1-x86_64.pkg.tar.zst";
      sha256 = "eba85316fdf63265285624baa22724fbb93e15901696f99d2c2cbde2162ad71d";
    }
    {
      repo = "core";
      file = "libunistring-1.4.2-1-x86_64.pkg.tar.zst";
      sha256 = "582625bc02e710b587f4ed319e5c7ad29fd5d4d424b6384f125fc094f07ce590";
    }
    {
      repo = "core";
      file = "libverto-0.3.2-6-x86_64.pkg.tar.zst";
      sha256 = "d0965b1b256e330e300c2bc3c699afa24f2d800dc476541039d452b606309496";
    }
    {
      repo = "core";
      file = "libxcrypt-4.5.2-1-x86_64.pkg.tar.zst";
      sha256 = "7d324b88963786491391468203701efd2c812798a9c3fbcc4ff8a4ddb2d9f276";
    }
    {
      repo = "core";
      file = "libxml2-2.15.4-1-x86_64.pkg.tar.zst";
      sha256 = "a6b5c30f51a7ca7c85348de8e83280e6825a8f3e193cc6916ecd8e695d4a24bb";
    }
    {
      repo = "core";
      file = "linux-api-headers-7.3-1-x86_64.pkg.tar.zst";
      sha256 = "a5a6f5fc8922ef454c54e65e321906183e6606acaadaf416896dcbc44f2194ed";
    }
    {
      repo = "extra";
      file = "llhttp-9.3.1-1-x86_64.pkg.tar.zst";
      sha256 = "e93332a577aacebdef11d0626df9a4f45dd6468187309693ccaa8de1547dc71c";
    }
    {
      repo = "extra";
      file = "lmdb-0.9.35-1-x86_64.pkg.tar.zst";
      sha256 = "50ae8083860e1ffadf4fab3c173a043fd97be41f5ceda7d2e77c528cd84d2386";
    }
    {
      repo = "extra";
      file = "lowdown-3.2.1-1-x86_64.pkg.tar.zst";
      sha256 = "6500037933692dc0c38211b142779fa54d554463a710d91b12912e5994c90a19";
    }
    {
      repo = "core";
      file = "lz4-1:1.11.1-1-x86_64.pkg.tar.zst";
      sha256 = "38ba71e406d8aae5bf90423959163e7a60933a0c0a540e84f32fdee02ca769e3";
    }
    {
      repo = "core";
      file = "ncurses-6.6-2-x86_64.pkg.tar.zst";
      sha256 = "9b80390fd681121443a45a51b74e2e2ade245ce22af8769915d63165b727e27c";
    }
    {
      repo = "core";
      file = "nettle-4.0-1-x86_64.pkg.tar.zst";
      sha256 = "679138a8405ca383aba7836d54fdc282db9394b7dc23c097b8965f70119adf13";
    }
    {
      repo = "extra";
      file = "nix-2.36.0-1-x86_64.pkg.tar.zst";
      sha256 = "755ed53e0ef262528b19d2e24368726660dc6689f502f965f10213bab405989b";
    }
    {
      repo = "extra";
      file = "nix-busybox-1.37.0-1-x86_64.pkg.tar.zst";
      sha256 = "26214f4b3a5a4f78ac768de54c4b764ba42d6e6c0d189e3ea684a1ded9cb34d7";
    }
    {
      repo = "extra";
      file = "nlohmann-json-3.12.0-3-any.pkg.tar.zst";
      sha256 = "ee80739bc75fbec384b78751143f2561d058985899b435fd68e55ad068f75f04";
    }
    {
      repo = "extra";
      file = "onetbb-2023.2.0-1-x86_64.pkg.tar.zst";
      sha256 = "57ea5d3abfd19b03c891de8bb1902a5c07ea4dc700d0b36bb118e32c7d0aacda";
    }
    {
      repo = "core";
      file = "openssl-4.1.0-1-x86_64.pkg.tar.zst";
      sha256 = "424dd78c9225ffdc45d9862694a1bad83a404b73585cc1a7e6f78e1ef0eadfd4";
    }
    {
      repo = "core";
      file = "openssl-3-3.5.9-2-x86_64.pkg.tar.zst";
      sha256 = "55dd3d5f196e0f43c723cdcab77d9398303b0cb753d2e42826c93f8941a330f0";
    }
    {
      repo = "core";
      file = "p11-kit-0.26.6-1-x86_64.pkg.tar.zst";
      sha256 = "64c16ca1b6eba940050eb774f9a69baaa739bb034d31b083bf1472e299b3081e";
    }
    {
      repo = "core";
      file = "pam-1.7.3-1-x86_64.pkg.tar.zst";
      sha256 = "78edd987656671b1995412b60ac1a1ae92f7110a14ea3722c2ef3a81e928d7fb";
    }
    {
      repo = "core";
      file = "pambase-20260616-1-any.pkg.tar.zst";
      sha256 = "306265b486e3f7d2854d583202409cdd90f131368c92aa56f845822a5d2bbf65";
    }
    {
      repo = "core";
      file = "pcre2-10.49-1-x86_64.pkg.tar.zst";
      sha256 = "e37f4152ff869a6ba050ad08307d7b6b474f4d48cbe0c6ccc01ce9118a774dbf";
    }
    {
      repo = "core";
      file = "readline-8.3.6-1-x86_64.pkg.tar.zst";
      sha256 = "016b2aeebfbe9dfb89283c52bb49487d95ea23a875d477da42d000a793613020";
    }
    {
      repo = "extra";
      file = "s2n-tls-1.7.11-2-x86_64.pkg.tar.zst";
      sha256 = "5c1efdd44d87e316a0c3fb57fab3b75e5231087f0a318ce3759bfe7d5fa8065b";
    }
    {
      repo = "core";
      file = "sqlite-3.54.1-1-x86_64.pkg.tar.zst";
      sha256 = "d2584b4d8455bffe0f6acee34837f416248e624578ead28fe5b24d7ce94d1073";
    }
    {
      repo = "core";
      file = "systemd-libs-262.2-1-x86_64.pkg.tar.zst";
      sha256 = "82c6dd9412435fd1df971419554fd1c156cf0dca541cf1d34a7b0017cbf264d3";
    }
    {
      repo = "core";
      file = "tzdata-2026f-1-x86_64.pkg.tar.zst";
      sha256 = "01436856cacfbac7eb539a25a91570f6c6a806d3bd2bfb2bcdf79e8bc49af5f4";
    }
    {
      repo = "core";
      file = "util-linux-libs-2.42.4-1-x86_64.pkg.tar.zst";
      sha256 = "56075bc7da9be4470da36a040195f98aac0afbc1edcc7e4f27e6d267dcaf9f37";
    }
    {
      repo = "core";
      file = "xz-5.8.4-1-x86_64.pkg.tar.zst";
      sha256 = "89b8e777c8f7a39413e1b223d4c212caec6ddd9470b3d1ea1d5161bcc6215c04";
    }
    {
      repo = "core";
      file = "zlib-1:1.4-1-x86_64.pkg.tar.zst";
      sha256 = "a56796509f9b9e953e31b2fbeef5ae6bb61bff7e3e84cde3f4184581e9eb810c";
    }
    {
      repo = "core";
      file = "zstd-1.6.0-1-x86_64.pkg.tar.zst";
      sha256 = "db992d0d45957537d9839328060eea985cb30981622f3f9f71b70092ec203b7e";
    }
  ];
}
