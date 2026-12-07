/* Regression: VALIGND/VALIGNQ (512-bit, and the AVX512VL 256-bit forms) and
 * VPBLENDMD/VPBLENDMQ 512-bit.
 *
 * Expected values come from a scalar model of the Intel SDM definitions:
 *   valign{d,q}: the low N elements of (a:b) shifted right by n = imm mod N,
 *                with a as the high half, so element i is b[i+n] while
 *                i+n < N and a[i+n-N] otherwise.
 *   blend{d,q}:  element i is w[i] where mask bit i is set, else a[i].
 *
 * The alignr intrinsics need a compile-time immediate (GCC requires one), so
 * every immediate in 0..255 gets its own small function with a constant. The
 * functions are not one big switch on purpose: lccc -O2 miscompiles large
 * switches over these intrinsics (see tests/regression/known-bugs/), and this
 * test is about valign semantics. The file compiles unchanged under lccc and
 * GCC 16.
 */
#include <immintrin.h>
#include <stdio.h>
#include <string.h>

static int failures;

#define CHECK(cond, ...)                                    \
    do {                                                    \
        if (!(cond)) {                                      \
            failures++;                                     \
            if (failures <= 40) {                           \
                printf("FAIL %s:%d: ", __FILE__, __LINE__); \
                printf(__VA_ARGS__);                        \
                printf("\n");                               \
            }                                               \
        }                                                   \
    } while (0)

#define CHK_d512(I)                                                     \
    do {                                                                 \
        int want[16], got[16];                                          \
        for (int i = 0; i < 16; i++) {                                  \
            int s = i + ((I) & 15);                                         \
            want[i] = (s < 16) ? b[s] : a[s - 16];                      \
        }                                                                \
        __m512i r = _mm512_alignr_epi32(_mm512_loadu_si512(a), _mm512_loadu_si512(b), (I));                            \
        _mm512_storeu_si512(got, r);                                                     \
        CHECK(memcmp(got, want, sizeof want) == 0, "valignd512 imm=%d", (I)); \
    } while (0)
static void d512_0(const int *a, const int *b) { CHK_d512(0); }
static void d512_1(const int *a, const int *b) { CHK_d512(1); }
static void d512_2(const int *a, const int *b) { CHK_d512(2); }
static void d512_3(const int *a, const int *b) { CHK_d512(3); }
static void d512_4(const int *a, const int *b) { CHK_d512(4); }
static void d512_5(const int *a, const int *b) { CHK_d512(5); }
static void d512_6(const int *a, const int *b) { CHK_d512(6); }
static void d512_7(const int *a, const int *b) { CHK_d512(7); }
static void d512_8(const int *a, const int *b) { CHK_d512(8); }
static void d512_9(const int *a, const int *b) { CHK_d512(9); }
static void d512_10(const int *a, const int *b) { CHK_d512(10); }
static void d512_11(const int *a, const int *b) { CHK_d512(11); }
static void d512_12(const int *a, const int *b) { CHK_d512(12); }
static void d512_13(const int *a, const int *b) { CHK_d512(13); }
static void d512_14(const int *a, const int *b) { CHK_d512(14); }
static void d512_15(const int *a, const int *b) { CHK_d512(15); }
static void d512_16(const int *a, const int *b) { CHK_d512(16); }
static void d512_17(const int *a, const int *b) { CHK_d512(17); }
static void d512_18(const int *a, const int *b) { CHK_d512(18); }
static void d512_19(const int *a, const int *b) { CHK_d512(19); }
static void d512_20(const int *a, const int *b) { CHK_d512(20); }
static void d512_21(const int *a, const int *b) { CHK_d512(21); }
static void d512_22(const int *a, const int *b) { CHK_d512(22); }
static void d512_23(const int *a, const int *b) { CHK_d512(23); }
static void d512_24(const int *a, const int *b) { CHK_d512(24); }
static void d512_25(const int *a, const int *b) { CHK_d512(25); }
static void d512_26(const int *a, const int *b) { CHK_d512(26); }
static void d512_27(const int *a, const int *b) { CHK_d512(27); }
static void d512_28(const int *a, const int *b) { CHK_d512(28); }
static void d512_29(const int *a, const int *b) { CHK_d512(29); }
static void d512_30(const int *a, const int *b) { CHK_d512(30); }
static void d512_31(const int *a, const int *b) { CHK_d512(31); }
static void d512_32(const int *a, const int *b) { CHK_d512(32); }
static void d512_33(const int *a, const int *b) { CHK_d512(33); }
static void d512_34(const int *a, const int *b) { CHK_d512(34); }
static void d512_35(const int *a, const int *b) { CHK_d512(35); }
static void d512_36(const int *a, const int *b) { CHK_d512(36); }
static void d512_37(const int *a, const int *b) { CHK_d512(37); }
static void d512_38(const int *a, const int *b) { CHK_d512(38); }
static void d512_39(const int *a, const int *b) { CHK_d512(39); }
static void d512_40(const int *a, const int *b) { CHK_d512(40); }
static void d512_41(const int *a, const int *b) { CHK_d512(41); }
static void d512_42(const int *a, const int *b) { CHK_d512(42); }
static void d512_43(const int *a, const int *b) { CHK_d512(43); }
static void d512_44(const int *a, const int *b) { CHK_d512(44); }
static void d512_45(const int *a, const int *b) { CHK_d512(45); }
static void d512_46(const int *a, const int *b) { CHK_d512(46); }
static void d512_47(const int *a, const int *b) { CHK_d512(47); }
static void d512_48(const int *a, const int *b) { CHK_d512(48); }
static void d512_49(const int *a, const int *b) { CHK_d512(49); }
static void d512_50(const int *a, const int *b) { CHK_d512(50); }
static void d512_51(const int *a, const int *b) { CHK_d512(51); }
static void d512_52(const int *a, const int *b) { CHK_d512(52); }
static void d512_53(const int *a, const int *b) { CHK_d512(53); }
static void d512_54(const int *a, const int *b) { CHK_d512(54); }
static void d512_55(const int *a, const int *b) { CHK_d512(55); }
static void d512_56(const int *a, const int *b) { CHK_d512(56); }
static void d512_57(const int *a, const int *b) { CHK_d512(57); }
static void d512_58(const int *a, const int *b) { CHK_d512(58); }
static void d512_59(const int *a, const int *b) { CHK_d512(59); }
static void d512_60(const int *a, const int *b) { CHK_d512(60); }
static void d512_61(const int *a, const int *b) { CHK_d512(61); }
static void d512_62(const int *a, const int *b) { CHK_d512(62); }
static void d512_63(const int *a, const int *b) { CHK_d512(63); }
static void d512_64(const int *a, const int *b) { CHK_d512(64); }
static void d512_65(const int *a, const int *b) { CHK_d512(65); }
static void d512_66(const int *a, const int *b) { CHK_d512(66); }
static void d512_67(const int *a, const int *b) { CHK_d512(67); }
static void d512_68(const int *a, const int *b) { CHK_d512(68); }
static void d512_69(const int *a, const int *b) { CHK_d512(69); }
static void d512_70(const int *a, const int *b) { CHK_d512(70); }
static void d512_71(const int *a, const int *b) { CHK_d512(71); }
static void d512_72(const int *a, const int *b) { CHK_d512(72); }
static void d512_73(const int *a, const int *b) { CHK_d512(73); }
static void d512_74(const int *a, const int *b) { CHK_d512(74); }
static void d512_75(const int *a, const int *b) { CHK_d512(75); }
static void d512_76(const int *a, const int *b) { CHK_d512(76); }
static void d512_77(const int *a, const int *b) { CHK_d512(77); }
static void d512_78(const int *a, const int *b) { CHK_d512(78); }
static void d512_79(const int *a, const int *b) { CHK_d512(79); }
static void d512_80(const int *a, const int *b) { CHK_d512(80); }
static void d512_81(const int *a, const int *b) { CHK_d512(81); }
static void d512_82(const int *a, const int *b) { CHK_d512(82); }
static void d512_83(const int *a, const int *b) { CHK_d512(83); }
static void d512_84(const int *a, const int *b) { CHK_d512(84); }
static void d512_85(const int *a, const int *b) { CHK_d512(85); }
static void d512_86(const int *a, const int *b) { CHK_d512(86); }
static void d512_87(const int *a, const int *b) { CHK_d512(87); }
static void d512_88(const int *a, const int *b) { CHK_d512(88); }
static void d512_89(const int *a, const int *b) { CHK_d512(89); }
static void d512_90(const int *a, const int *b) { CHK_d512(90); }
static void d512_91(const int *a, const int *b) { CHK_d512(91); }
static void d512_92(const int *a, const int *b) { CHK_d512(92); }
static void d512_93(const int *a, const int *b) { CHK_d512(93); }
static void d512_94(const int *a, const int *b) { CHK_d512(94); }
static void d512_95(const int *a, const int *b) { CHK_d512(95); }
static void d512_96(const int *a, const int *b) { CHK_d512(96); }
static void d512_97(const int *a, const int *b) { CHK_d512(97); }
static void d512_98(const int *a, const int *b) { CHK_d512(98); }
static void d512_99(const int *a, const int *b) { CHK_d512(99); }
static void d512_100(const int *a, const int *b) { CHK_d512(100); }
static void d512_101(const int *a, const int *b) { CHK_d512(101); }
static void d512_102(const int *a, const int *b) { CHK_d512(102); }
static void d512_103(const int *a, const int *b) { CHK_d512(103); }
static void d512_104(const int *a, const int *b) { CHK_d512(104); }
static void d512_105(const int *a, const int *b) { CHK_d512(105); }
static void d512_106(const int *a, const int *b) { CHK_d512(106); }
static void d512_107(const int *a, const int *b) { CHK_d512(107); }
static void d512_108(const int *a, const int *b) { CHK_d512(108); }
static void d512_109(const int *a, const int *b) { CHK_d512(109); }
static void d512_110(const int *a, const int *b) { CHK_d512(110); }
static void d512_111(const int *a, const int *b) { CHK_d512(111); }
static void d512_112(const int *a, const int *b) { CHK_d512(112); }
static void d512_113(const int *a, const int *b) { CHK_d512(113); }
static void d512_114(const int *a, const int *b) { CHK_d512(114); }
static void d512_115(const int *a, const int *b) { CHK_d512(115); }
static void d512_116(const int *a, const int *b) { CHK_d512(116); }
static void d512_117(const int *a, const int *b) { CHK_d512(117); }
static void d512_118(const int *a, const int *b) { CHK_d512(118); }
static void d512_119(const int *a, const int *b) { CHK_d512(119); }
static void d512_120(const int *a, const int *b) { CHK_d512(120); }
static void d512_121(const int *a, const int *b) { CHK_d512(121); }
static void d512_122(const int *a, const int *b) { CHK_d512(122); }
static void d512_123(const int *a, const int *b) { CHK_d512(123); }
static void d512_124(const int *a, const int *b) { CHK_d512(124); }
static void d512_125(const int *a, const int *b) { CHK_d512(125); }
static void d512_126(const int *a, const int *b) { CHK_d512(126); }
static void d512_127(const int *a, const int *b) { CHK_d512(127); }
static void d512_128(const int *a, const int *b) { CHK_d512(128); }
static void d512_129(const int *a, const int *b) { CHK_d512(129); }
static void d512_130(const int *a, const int *b) { CHK_d512(130); }
static void d512_131(const int *a, const int *b) { CHK_d512(131); }
static void d512_132(const int *a, const int *b) { CHK_d512(132); }
static void d512_133(const int *a, const int *b) { CHK_d512(133); }
static void d512_134(const int *a, const int *b) { CHK_d512(134); }
static void d512_135(const int *a, const int *b) { CHK_d512(135); }
static void d512_136(const int *a, const int *b) { CHK_d512(136); }
static void d512_137(const int *a, const int *b) { CHK_d512(137); }
static void d512_138(const int *a, const int *b) { CHK_d512(138); }
static void d512_139(const int *a, const int *b) { CHK_d512(139); }
static void d512_140(const int *a, const int *b) { CHK_d512(140); }
static void d512_141(const int *a, const int *b) { CHK_d512(141); }
static void d512_142(const int *a, const int *b) { CHK_d512(142); }
static void d512_143(const int *a, const int *b) { CHK_d512(143); }
static void d512_144(const int *a, const int *b) { CHK_d512(144); }
static void d512_145(const int *a, const int *b) { CHK_d512(145); }
static void d512_146(const int *a, const int *b) { CHK_d512(146); }
static void d512_147(const int *a, const int *b) { CHK_d512(147); }
static void d512_148(const int *a, const int *b) { CHK_d512(148); }
static void d512_149(const int *a, const int *b) { CHK_d512(149); }
static void d512_150(const int *a, const int *b) { CHK_d512(150); }
static void d512_151(const int *a, const int *b) { CHK_d512(151); }
static void d512_152(const int *a, const int *b) { CHK_d512(152); }
static void d512_153(const int *a, const int *b) { CHK_d512(153); }
static void d512_154(const int *a, const int *b) { CHK_d512(154); }
static void d512_155(const int *a, const int *b) { CHK_d512(155); }
static void d512_156(const int *a, const int *b) { CHK_d512(156); }
static void d512_157(const int *a, const int *b) { CHK_d512(157); }
static void d512_158(const int *a, const int *b) { CHK_d512(158); }
static void d512_159(const int *a, const int *b) { CHK_d512(159); }
static void d512_160(const int *a, const int *b) { CHK_d512(160); }
static void d512_161(const int *a, const int *b) { CHK_d512(161); }
static void d512_162(const int *a, const int *b) { CHK_d512(162); }
static void d512_163(const int *a, const int *b) { CHK_d512(163); }
static void d512_164(const int *a, const int *b) { CHK_d512(164); }
static void d512_165(const int *a, const int *b) { CHK_d512(165); }
static void d512_166(const int *a, const int *b) { CHK_d512(166); }
static void d512_167(const int *a, const int *b) { CHK_d512(167); }
static void d512_168(const int *a, const int *b) { CHK_d512(168); }
static void d512_169(const int *a, const int *b) { CHK_d512(169); }
static void d512_170(const int *a, const int *b) { CHK_d512(170); }
static void d512_171(const int *a, const int *b) { CHK_d512(171); }
static void d512_172(const int *a, const int *b) { CHK_d512(172); }
static void d512_173(const int *a, const int *b) { CHK_d512(173); }
static void d512_174(const int *a, const int *b) { CHK_d512(174); }
static void d512_175(const int *a, const int *b) { CHK_d512(175); }
static void d512_176(const int *a, const int *b) { CHK_d512(176); }
static void d512_177(const int *a, const int *b) { CHK_d512(177); }
static void d512_178(const int *a, const int *b) { CHK_d512(178); }
static void d512_179(const int *a, const int *b) { CHK_d512(179); }
static void d512_180(const int *a, const int *b) { CHK_d512(180); }
static void d512_181(const int *a, const int *b) { CHK_d512(181); }
static void d512_182(const int *a, const int *b) { CHK_d512(182); }
static void d512_183(const int *a, const int *b) { CHK_d512(183); }
static void d512_184(const int *a, const int *b) { CHK_d512(184); }
static void d512_185(const int *a, const int *b) { CHK_d512(185); }
static void d512_186(const int *a, const int *b) { CHK_d512(186); }
static void d512_187(const int *a, const int *b) { CHK_d512(187); }
static void d512_188(const int *a, const int *b) { CHK_d512(188); }
static void d512_189(const int *a, const int *b) { CHK_d512(189); }
static void d512_190(const int *a, const int *b) { CHK_d512(190); }
static void d512_191(const int *a, const int *b) { CHK_d512(191); }
static void d512_192(const int *a, const int *b) { CHK_d512(192); }
static void d512_193(const int *a, const int *b) { CHK_d512(193); }
static void d512_194(const int *a, const int *b) { CHK_d512(194); }
static void d512_195(const int *a, const int *b) { CHK_d512(195); }
static void d512_196(const int *a, const int *b) { CHK_d512(196); }
static void d512_197(const int *a, const int *b) { CHK_d512(197); }
static void d512_198(const int *a, const int *b) { CHK_d512(198); }
static void d512_199(const int *a, const int *b) { CHK_d512(199); }
static void d512_200(const int *a, const int *b) { CHK_d512(200); }
static void d512_201(const int *a, const int *b) { CHK_d512(201); }
static void d512_202(const int *a, const int *b) { CHK_d512(202); }
static void d512_203(const int *a, const int *b) { CHK_d512(203); }
static void d512_204(const int *a, const int *b) { CHK_d512(204); }
static void d512_205(const int *a, const int *b) { CHK_d512(205); }
static void d512_206(const int *a, const int *b) { CHK_d512(206); }
static void d512_207(const int *a, const int *b) { CHK_d512(207); }
static void d512_208(const int *a, const int *b) { CHK_d512(208); }
static void d512_209(const int *a, const int *b) { CHK_d512(209); }
static void d512_210(const int *a, const int *b) { CHK_d512(210); }
static void d512_211(const int *a, const int *b) { CHK_d512(211); }
static void d512_212(const int *a, const int *b) { CHK_d512(212); }
static void d512_213(const int *a, const int *b) { CHK_d512(213); }
static void d512_214(const int *a, const int *b) { CHK_d512(214); }
static void d512_215(const int *a, const int *b) { CHK_d512(215); }
static void d512_216(const int *a, const int *b) { CHK_d512(216); }
static void d512_217(const int *a, const int *b) { CHK_d512(217); }
static void d512_218(const int *a, const int *b) { CHK_d512(218); }
static void d512_219(const int *a, const int *b) { CHK_d512(219); }
static void d512_220(const int *a, const int *b) { CHK_d512(220); }
static void d512_221(const int *a, const int *b) { CHK_d512(221); }
static void d512_222(const int *a, const int *b) { CHK_d512(222); }
static void d512_223(const int *a, const int *b) { CHK_d512(223); }
static void d512_224(const int *a, const int *b) { CHK_d512(224); }
static void d512_225(const int *a, const int *b) { CHK_d512(225); }
static void d512_226(const int *a, const int *b) { CHK_d512(226); }
static void d512_227(const int *a, const int *b) { CHK_d512(227); }
static void d512_228(const int *a, const int *b) { CHK_d512(228); }
static void d512_229(const int *a, const int *b) { CHK_d512(229); }
static void d512_230(const int *a, const int *b) { CHK_d512(230); }
static void d512_231(const int *a, const int *b) { CHK_d512(231); }
static void d512_232(const int *a, const int *b) { CHK_d512(232); }
static void d512_233(const int *a, const int *b) { CHK_d512(233); }
static void d512_234(const int *a, const int *b) { CHK_d512(234); }
static void d512_235(const int *a, const int *b) { CHK_d512(235); }
static void d512_236(const int *a, const int *b) { CHK_d512(236); }
static void d512_237(const int *a, const int *b) { CHK_d512(237); }
static void d512_238(const int *a, const int *b) { CHK_d512(238); }
static void d512_239(const int *a, const int *b) { CHK_d512(239); }
static void d512_240(const int *a, const int *b) { CHK_d512(240); }
static void d512_241(const int *a, const int *b) { CHK_d512(241); }
static void d512_242(const int *a, const int *b) { CHK_d512(242); }
static void d512_243(const int *a, const int *b) { CHK_d512(243); }
static void d512_244(const int *a, const int *b) { CHK_d512(244); }
static void d512_245(const int *a, const int *b) { CHK_d512(245); }
static void d512_246(const int *a, const int *b) { CHK_d512(246); }
static void d512_247(const int *a, const int *b) { CHK_d512(247); }
static void d512_248(const int *a, const int *b) { CHK_d512(248); }
static void d512_249(const int *a, const int *b) { CHK_d512(249); }
static void d512_250(const int *a, const int *b) { CHK_d512(250); }
static void d512_251(const int *a, const int *b) { CHK_d512(251); }
static void d512_252(const int *a, const int *b) { CHK_d512(252); }
static void d512_253(const int *a, const int *b) { CHK_d512(253); }
static void d512_254(const int *a, const int *b) { CHK_d512(254); }
static void d512_255(const int *a, const int *b) { CHK_d512(255); }
static void (*const d512_tab[256])(const int *, const int *) = {
    d512_0, d512_1, d512_2, d512_3, d512_4, d512_5, d512_6, d512_7,
    d512_8, d512_9, d512_10, d512_11, d512_12, d512_13, d512_14, d512_15,
    d512_16, d512_17, d512_18, d512_19, d512_20, d512_21, d512_22, d512_23,
    d512_24, d512_25, d512_26, d512_27, d512_28, d512_29, d512_30, d512_31,
    d512_32, d512_33, d512_34, d512_35, d512_36, d512_37, d512_38, d512_39,
    d512_40, d512_41, d512_42, d512_43, d512_44, d512_45, d512_46, d512_47,
    d512_48, d512_49, d512_50, d512_51, d512_52, d512_53, d512_54, d512_55,
    d512_56, d512_57, d512_58, d512_59, d512_60, d512_61, d512_62, d512_63,
    d512_64, d512_65, d512_66, d512_67, d512_68, d512_69, d512_70, d512_71,
    d512_72, d512_73, d512_74, d512_75, d512_76, d512_77, d512_78, d512_79,
    d512_80, d512_81, d512_82, d512_83, d512_84, d512_85, d512_86, d512_87,
    d512_88, d512_89, d512_90, d512_91, d512_92, d512_93, d512_94, d512_95,
    d512_96, d512_97, d512_98, d512_99, d512_100, d512_101, d512_102, d512_103,
    d512_104, d512_105, d512_106, d512_107, d512_108, d512_109, d512_110, d512_111,
    d512_112, d512_113, d512_114, d512_115, d512_116, d512_117, d512_118, d512_119,
    d512_120, d512_121, d512_122, d512_123, d512_124, d512_125, d512_126, d512_127,
    d512_128, d512_129, d512_130, d512_131, d512_132, d512_133, d512_134, d512_135,
    d512_136, d512_137, d512_138, d512_139, d512_140, d512_141, d512_142, d512_143,
    d512_144, d512_145, d512_146, d512_147, d512_148, d512_149, d512_150, d512_151,
    d512_152, d512_153, d512_154, d512_155, d512_156, d512_157, d512_158, d512_159,
    d512_160, d512_161, d512_162, d512_163, d512_164, d512_165, d512_166, d512_167,
    d512_168, d512_169, d512_170, d512_171, d512_172, d512_173, d512_174, d512_175,
    d512_176, d512_177, d512_178, d512_179, d512_180, d512_181, d512_182, d512_183,
    d512_184, d512_185, d512_186, d512_187, d512_188, d512_189, d512_190, d512_191,
    d512_192, d512_193, d512_194, d512_195, d512_196, d512_197, d512_198, d512_199,
    d512_200, d512_201, d512_202, d512_203, d512_204, d512_205, d512_206, d512_207,
    d512_208, d512_209, d512_210, d512_211, d512_212, d512_213, d512_214, d512_215,
    d512_216, d512_217, d512_218, d512_219, d512_220, d512_221, d512_222, d512_223,
    d512_224, d512_225, d512_226, d512_227, d512_228, d512_229, d512_230, d512_231,
    d512_232, d512_233, d512_234, d512_235, d512_236, d512_237, d512_238, d512_239,
    d512_240, d512_241, d512_242, d512_243, d512_244, d512_245, d512_246, d512_247,
    d512_248, d512_249, d512_250, d512_251, d512_252, d512_253, d512_254, d512_255,
};

#define CHK_q512(I)                                                     \
    do {                                                                 \
        long long want[8], got[8];                                          \
        for (int i = 0; i < 8; i++) {                                  \
            int s = i + ((I) & 7);                                         \
            want[i] = (s < 8) ? b[s] : a[s - 8];                      \
        }                                                                \
        __m512i r = _mm512_alignr_epi64(_mm512_loadu_si512(a), _mm512_loadu_si512(b), (I));                            \
        _mm512_storeu_si512(got, r);                                                     \
        CHECK(memcmp(got, want, sizeof want) == 0, "valignq512 imm=%d", (I)); \
    } while (0)
static void q512_0(const long long *a, const long long *b) { CHK_q512(0); }
static void q512_1(const long long *a, const long long *b) { CHK_q512(1); }
static void q512_2(const long long *a, const long long *b) { CHK_q512(2); }
static void q512_3(const long long *a, const long long *b) { CHK_q512(3); }
static void q512_4(const long long *a, const long long *b) { CHK_q512(4); }
static void q512_5(const long long *a, const long long *b) { CHK_q512(5); }
static void q512_6(const long long *a, const long long *b) { CHK_q512(6); }
static void q512_7(const long long *a, const long long *b) { CHK_q512(7); }
static void q512_8(const long long *a, const long long *b) { CHK_q512(8); }
static void q512_9(const long long *a, const long long *b) { CHK_q512(9); }
static void q512_10(const long long *a, const long long *b) { CHK_q512(10); }
static void q512_11(const long long *a, const long long *b) { CHK_q512(11); }
static void q512_12(const long long *a, const long long *b) { CHK_q512(12); }
static void q512_13(const long long *a, const long long *b) { CHK_q512(13); }
static void q512_14(const long long *a, const long long *b) { CHK_q512(14); }
static void q512_15(const long long *a, const long long *b) { CHK_q512(15); }
static void q512_16(const long long *a, const long long *b) { CHK_q512(16); }
static void q512_17(const long long *a, const long long *b) { CHK_q512(17); }
static void q512_18(const long long *a, const long long *b) { CHK_q512(18); }
static void q512_19(const long long *a, const long long *b) { CHK_q512(19); }
static void q512_20(const long long *a, const long long *b) { CHK_q512(20); }
static void q512_21(const long long *a, const long long *b) { CHK_q512(21); }
static void q512_22(const long long *a, const long long *b) { CHK_q512(22); }
static void q512_23(const long long *a, const long long *b) { CHK_q512(23); }
static void q512_24(const long long *a, const long long *b) { CHK_q512(24); }
static void q512_25(const long long *a, const long long *b) { CHK_q512(25); }
static void q512_26(const long long *a, const long long *b) { CHK_q512(26); }
static void q512_27(const long long *a, const long long *b) { CHK_q512(27); }
static void q512_28(const long long *a, const long long *b) { CHK_q512(28); }
static void q512_29(const long long *a, const long long *b) { CHK_q512(29); }
static void q512_30(const long long *a, const long long *b) { CHK_q512(30); }
static void q512_31(const long long *a, const long long *b) { CHK_q512(31); }
static void q512_32(const long long *a, const long long *b) { CHK_q512(32); }
static void q512_33(const long long *a, const long long *b) { CHK_q512(33); }
static void q512_34(const long long *a, const long long *b) { CHK_q512(34); }
static void q512_35(const long long *a, const long long *b) { CHK_q512(35); }
static void q512_36(const long long *a, const long long *b) { CHK_q512(36); }
static void q512_37(const long long *a, const long long *b) { CHK_q512(37); }
static void q512_38(const long long *a, const long long *b) { CHK_q512(38); }
static void q512_39(const long long *a, const long long *b) { CHK_q512(39); }
static void q512_40(const long long *a, const long long *b) { CHK_q512(40); }
static void q512_41(const long long *a, const long long *b) { CHK_q512(41); }
static void q512_42(const long long *a, const long long *b) { CHK_q512(42); }
static void q512_43(const long long *a, const long long *b) { CHK_q512(43); }
static void q512_44(const long long *a, const long long *b) { CHK_q512(44); }
static void q512_45(const long long *a, const long long *b) { CHK_q512(45); }
static void q512_46(const long long *a, const long long *b) { CHK_q512(46); }
static void q512_47(const long long *a, const long long *b) { CHK_q512(47); }
static void q512_48(const long long *a, const long long *b) { CHK_q512(48); }
static void q512_49(const long long *a, const long long *b) { CHK_q512(49); }
static void q512_50(const long long *a, const long long *b) { CHK_q512(50); }
static void q512_51(const long long *a, const long long *b) { CHK_q512(51); }
static void q512_52(const long long *a, const long long *b) { CHK_q512(52); }
static void q512_53(const long long *a, const long long *b) { CHK_q512(53); }
static void q512_54(const long long *a, const long long *b) { CHK_q512(54); }
static void q512_55(const long long *a, const long long *b) { CHK_q512(55); }
static void q512_56(const long long *a, const long long *b) { CHK_q512(56); }
static void q512_57(const long long *a, const long long *b) { CHK_q512(57); }
static void q512_58(const long long *a, const long long *b) { CHK_q512(58); }
static void q512_59(const long long *a, const long long *b) { CHK_q512(59); }
static void q512_60(const long long *a, const long long *b) { CHK_q512(60); }
static void q512_61(const long long *a, const long long *b) { CHK_q512(61); }
static void q512_62(const long long *a, const long long *b) { CHK_q512(62); }
static void q512_63(const long long *a, const long long *b) { CHK_q512(63); }
static void q512_64(const long long *a, const long long *b) { CHK_q512(64); }
static void q512_65(const long long *a, const long long *b) { CHK_q512(65); }
static void q512_66(const long long *a, const long long *b) { CHK_q512(66); }
static void q512_67(const long long *a, const long long *b) { CHK_q512(67); }
static void q512_68(const long long *a, const long long *b) { CHK_q512(68); }
static void q512_69(const long long *a, const long long *b) { CHK_q512(69); }
static void q512_70(const long long *a, const long long *b) { CHK_q512(70); }
static void q512_71(const long long *a, const long long *b) { CHK_q512(71); }
static void q512_72(const long long *a, const long long *b) { CHK_q512(72); }
static void q512_73(const long long *a, const long long *b) { CHK_q512(73); }
static void q512_74(const long long *a, const long long *b) { CHK_q512(74); }
static void q512_75(const long long *a, const long long *b) { CHK_q512(75); }
static void q512_76(const long long *a, const long long *b) { CHK_q512(76); }
static void q512_77(const long long *a, const long long *b) { CHK_q512(77); }
static void q512_78(const long long *a, const long long *b) { CHK_q512(78); }
static void q512_79(const long long *a, const long long *b) { CHK_q512(79); }
static void q512_80(const long long *a, const long long *b) { CHK_q512(80); }
static void q512_81(const long long *a, const long long *b) { CHK_q512(81); }
static void q512_82(const long long *a, const long long *b) { CHK_q512(82); }
static void q512_83(const long long *a, const long long *b) { CHK_q512(83); }
static void q512_84(const long long *a, const long long *b) { CHK_q512(84); }
static void q512_85(const long long *a, const long long *b) { CHK_q512(85); }
static void q512_86(const long long *a, const long long *b) { CHK_q512(86); }
static void q512_87(const long long *a, const long long *b) { CHK_q512(87); }
static void q512_88(const long long *a, const long long *b) { CHK_q512(88); }
static void q512_89(const long long *a, const long long *b) { CHK_q512(89); }
static void q512_90(const long long *a, const long long *b) { CHK_q512(90); }
static void q512_91(const long long *a, const long long *b) { CHK_q512(91); }
static void q512_92(const long long *a, const long long *b) { CHK_q512(92); }
static void q512_93(const long long *a, const long long *b) { CHK_q512(93); }
static void q512_94(const long long *a, const long long *b) { CHK_q512(94); }
static void q512_95(const long long *a, const long long *b) { CHK_q512(95); }
static void q512_96(const long long *a, const long long *b) { CHK_q512(96); }
static void q512_97(const long long *a, const long long *b) { CHK_q512(97); }
static void q512_98(const long long *a, const long long *b) { CHK_q512(98); }
static void q512_99(const long long *a, const long long *b) { CHK_q512(99); }
static void q512_100(const long long *a, const long long *b) { CHK_q512(100); }
static void q512_101(const long long *a, const long long *b) { CHK_q512(101); }
static void q512_102(const long long *a, const long long *b) { CHK_q512(102); }
static void q512_103(const long long *a, const long long *b) { CHK_q512(103); }
static void q512_104(const long long *a, const long long *b) { CHK_q512(104); }
static void q512_105(const long long *a, const long long *b) { CHK_q512(105); }
static void q512_106(const long long *a, const long long *b) { CHK_q512(106); }
static void q512_107(const long long *a, const long long *b) { CHK_q512(107); }
static void q512_108(const long long *a, const long long *b) { CHK_q512(108); }
static void q512_109(const long long *a, const long long *b) { CHK_q512(109); }
static void q512_110(const long long *a, const long long *b) { CHK_q512(110); }
static void q512_111(const long long *a, const long long *b) { CHK_q512(111); }
static void q512_112(const long long *a, const long long *b) { CHK_q512(112); }
static void q512_113(const long long *a, const long long *b) { CHK_q512(113); }
static void q512_114(const long long *a, const long long *b) { CHK_q512(114); }
static void q512_115(const long long *a, const long long *b) { CHK_q512(115); }
static void q512_116(const long long *a, const long long *b) { CHK_q512(116); }
static void q512_117(const long long *a, const long long *b) { CHK_q512(117); }
static void q512_118(const long long *a, const long long *b) { CHK_q512(118); }
static void q512_119(const long long *a, const long long *b) { CHK_q512(119); }
static void q512_120(const long long *a, const long long *b) { CHK_q512(120); }
static void q512_121(const long long *a, const long long *b) { CHK_q512(121); }
static void q512_122(const long long *a, const long long *b) { CHK_q512(122); }
static void q512_123(const long long *a, const long long *b) { CHK_q512(123); }
static void q512_124(const long long *a, const long long *b) { CHK_q512(124); }
static void q512_125(const long long *a, const long long *b) { CHK_q512(125); }
static void q512_126(const long long *a, const long long *b) { CHK_q512(126); }
static void q512_127(const long long *a, const long long *b) { CHK_q512(127); }
static void q512_128(const long long *a, const long long *b) { CHK_q512(128); }
static void q512_129(const long long *a, const long long *b) { CHK_q512(129); }
static void q512_130(const long long *a, const long long *b) { CHK_q512(130); }
static void q512_131(const long long *a, const long long *b) { CHK_q512(131); }
static void q512_132(const long long *a, const long long *b) { CHK_q512(132); }
static void q512_133(const long long *a, const long long *b) { CHK_q512(133); }
static void q512_134(const long long *a, const long long *b) { CHK_q512(134); }
static void q512_135(const long long *a, const long long *b) { CHK_q512(135); }
static void q512_136(const long long *a, const long long *b) { CHK_q512(136); }
static void q512_137(const long long *a, const long long *b) { CHK_q512(137); }
static void q512_138(const long long *a, const long long *b) { CHK_q512(138); }
static void q512_139(const long long *a, const long long *b) { CHK_q512(139); }
static void q512_140(const long long *a, const long long *b) { CHK_q512(140); }
static void q512_141(const long long *a, const long long *b) { CHK_q512(141); }
static void q512_142(const long long *a, const long long *b) { CHK_q512(142); }
static void q512_143(const long long *a, const long long *b) { CHK_q512(143); }
static void q512_144(const long long *a, const long long *b) { CHK_q512(144); }
static void q512_145(const long long *a, const long long *b) { CHK_q512(145); }
static void q512_146(const long long *a, const long long *b) { CHK_q512(146); }
static void q512_147(const long long *a, const long long *b) { CHK_q512(147); }
static void q512_148(const long long *a, const long long *b) { CHK_q512(148); }
static void q512_149(const long long *a, const long long *b) { CHK_q512(149); }
static void q512_150(const long long *a, const long long *b) { CHK_q512(150); }
static void q512_151(const long long *a, const long long *b) { CHK_q512(151); }
static void q512_152(const long long *a, const long long *b) { CHK_q512(152); }
static void q512_153(const long long *a, const long long *b) { CHK_q512(153); }
static void q512_154(const long long *a, const long long *b) { CHK_q512(154); }
static void q512_155(const long long *a, const long long *b) { CHK_q512(155); }
static void q512_156(const long long *a, const long long *b) { CHK_q512(156); }
static void q512_157(const long long *a, const long long *b) { CHK_q512(157); }
static void q512_158(const long long *a, const long long *b) { CHK_q512(158); }
static void q512_159(const long long *a, const long long *b) { CHK_q512(159); }
static void q512_160(const long long *a, const long long *b) { CHK_q512(160); }
static void q512_161(const long long *a, const long long *b) { CHK_q512(161); }
static void q512_162(const long long *a, const long long *b) { CHK_q512(162); }
static void q512_163(const long long *a, const long long *b) { CHK_q512(163); }
static void q512_164(const long long *a, const long long *b) { CHK_q512(164); }
static void q512_165(const long long *a, const long long *b) { CHK_q512(165); }
static void q512_166(const long long *a, const long long *b) { CHK_q512(166); }
static void q512_167(const long long *a, const long long *b) { CHK_q512(167); }
static void q512_168(const long long *a, const long long *b) { CHK_q512(168); }
static void q512_169(const long long *a, const long long *b) { CHK_q512(169); }
static void q512_170(const long long *a, const long long *b) { CHK_q512(170); }
static void q512_171(const long long *a, const long long *b) { CHK_q512(171); }
static void q512_172(const long long *a, const long long *b) { CHK_q512(172); }
static void q512_173(const long long *a, const long long *b) { CHK_q512(173); }
static void q512_174(const long long *a, const long long *b) { CHK_q512(174); }
static void q512_175(const long long *a, const long long *b) { CHK_q512(175); }
static void q512_176(const long long *a, const long long *b) { CHK_q512(176); }
static void q512_177(const long long *a, const long long *b) { CHK_q512(177); }
static void q512_178(const long long *a, const long long *b) { CHK_q512(178); }
static void q512_179(const long long *a, const long long *b) { CHK_q512(179); }
static void q512_180(const long long *a, const long long *b) { CHK_q512(180); }
static void q512_181(const long long *a, const long long *b) { CHK_q512(181); }
static void q512_182(const long long *a, const long long *b) { CHK_q512(182); }
static void q512_183(const long long *a, const long long *b) { CHK_q512(183); }
static void q512_184(const long long *a, const long long *b) { CHK_q512(184); }
static void q512_185(const long long *a, const long long *b) { CHK_q512(185); }
static void q512_186(const long long *a, const long long *b) { CHK_q512(186); }
static void q512_187(const long long *a, const long long *b) { CHK_q512(187); }
static void q512_188(const long long *a, const long long *b) { CHK_q512(188); }
static void q512_189(const long long *a, const long long *b) { CHK_q512(189); }
static void q512_190(const long long *a, const long long *b) { CHK_q512(190); }
static void q512_191(const long long *a, const long long *b) { CHK_q512(191); }
static void q512_192(const long long *a, const long long *b) { CHK_q512(192); }
static void q512_193(const long long *a, const long long *b) { CHK_q512(193); }
static void q512_194(const long long *a, const long long *b) { CHK_q512(194); }
static void q512_195(const long long *a, const long long *b) { CHK_q512(195); }
static void q512_196(const long long *a, const long long *b) { CHK_q512(196); }
static void q512_197(const long long *a, const long long *b) { CHK_q512(197); }
static void q512_198(const long long *a, const long long *b) { CHK_q512(198); }
static void q512_199(const long long *a, const long long *b) { CHK_q512(199); }
static void q512_200(const long long *a, const long long *b) { CHK_q512(200); }
static void q512_201(const long long *a, const long long *b) { CHK_q512(201); }
static void q512_202(const long long *a, const long long *b) { CHK_q512(202); }
static void q512_203(const long long *a, const long long *b) { CHK_q512(203); }
static void q512_204(const long long *a, const long long *b) { CHK_q512(204); }
static void q512_205(const long long *a, const long long *b) { CHK_q512(205); }
static void q512_206(const long long *a, const long long *b) { CHK_q512(206); }
static void q512_207(const long long *a, const long long *b) { CHK_q512(207); }
static void q512_208(const long long *a, const long long *b) { CHK_q512(208); }
static void q512_209(const long long *a, const long long *b) { CHK_q512(209); }
static void q512_210(const long long *a, const long long *b) { CHK_q512(210); }
static void q512_211(const long long *a, const long long *b) { CHK_q512(211); }
static void q512_212(const long long *a, const long long *b) { CHK_q512(212); }
static void q512_213(const long long *a, const long long *b) { CHK_q512(213); }
static void q512_214(const long long *a, const long long *b) { CHK_q512(214); }
static void q512_215(const long long *a, const long long *b) { CHK_q512(215); }
static void q512_216(const long long *a, const long long *b) { CHK_q512(216); }
static void q512_217(const long long *a, const long long *b) { CHK_q512(217); }
static void q512_218(const long long *a, const long long *b) { CHK_q512(218); }
static void q512_219(const long long *a, const long long *b) { CHK_q512(219); }
static void q512_220(const long long *a, const long long *b) { CHK_q512(220); }
static void q512_221(const long long *a, const long long *b) { CHK_q512(221); }
static void q512_222(const long long *a, const long long *b) { CHK_q512(222); }
static void q512_223(const long long *a, const long long *b) { CHK_q512(223); }
static void q512_224(const long long *a, const long long *b) { CHK_q512(224); }
static void q512_225(const long long *a, const long long *b) { CHK_q512(225); }
static void q512_226(const long long *a, const long long *b) { CHK_q512(226); }
static void q512_227(const long long *a, const long long *b) { CHK_q512(227); }
static void q512_228(const long long *a, const long long *b) { CHK_q512(228); }
static void q512_229(const long long *a, const long long *b) { CHK_q512(229); }
static void q512_230(const long long *a, const long long *b) { CHK_q512(230); }
static void q512_231(const long long *a, const long long *b) { CHK_q512(231); }
static void q512_232(const long long *a, const long long *b) { CHK_q512(232); }
static void q512_233(const long long *a, const long long *b) { CHK_q512(233); }
static void q512_234(const long long *a, const long long *b) { CHK_q512(234); }
static void q512_235(const long long *a, const long long *b) { CHK_q512(235); }
static void q512_236(const long long *a, const long long *b) { CHK_q512(236); }
static void q512_237(const long long *a, const long long *b) { CHK_q512(237); }
static void q512_238(const long long *a, const long long *b) { CHK_q512(238); }
static void q512_239(const long long *a, const long long *b) { CHK_q512(239); }
static void q512_240(const long long *a, const long long *b) { CHK_q512(240); }
static void q512_241(const long long *a, const long long *b) { CHK_q512(241); }
static void q512_242(const long long *a, const long long *b) { CHK_q512(242); }
static void q512_243(const long long *a, const long long *b) { CHK_q512(243); }
static void q512_244(const long long *a, const long long *b) { CHK_q512(244); }
static void q512_245(const long long *a, const long long *b) { CHK_q512(245); }
static void q512_246(const long long *a, const long long *b) { CHK_q512(246); }
static void q512_247(const long long *a, const long long *b) { CHK_q512(247); }
static void q512_248(const long long *a, const long long *b) { CHK_q512(248); }
static void q512_249(const long long *a, const long long *b) { CHK_q512(249); }
static void q512_250(const long long *a, const long long *b) { CHK_q512(250); }
static void q512_251(const long long *a, const long long *b) { CHK_q512(251); }
static void q512_252(const long long *a, const long long *b) { CHK_q512(252); }
static void q512_253(const long long *a, const long long *b) { CHK_q512(253); }
static void q512_254(const long long *a, const long long *b) { CHK_q512(254); }
static void q512_255(const long long *a, const long long *b) { CHK_q512(255); }
static void (*const q512_tab[256])(const long long *, const long long *) = {
    q512_0, q512_1, q512_2, q512_3, q512_4, q512_5, q512_6, q512_7,
    q512_8, q512_9, q512_10, q512_11, q512_12, q512_13, q512_14, q512_15,
    q512_16, q512_17, q512_18, q512_19, q512_20, q512_21, q512_22, q512_23,
    q512_24, q512_25, q512_26, q512_27, q512_28, q512_29, q512_30, q512_31,
    q512_32, q512_33, q512_34, q512_35, q512_36, q512_37, q512_38, q512_39,
    q512_40, q512_41, q512_42, q512_43, q512_44, q512_45, q512_46, q512_47,
    q512_48, q512_49, q512_50, q512_51, q512_52, q512_53, q512_54, q512_55,
    q512_56, q512_57, q512_58, q512_59, q512_60, q512_61, q512_62, q512_63,
    q512_64, q512_65, q512_66, q512_67, q512_68, q512_69, q512_70, q512_71,
    q512_72, q512_73, q512_74, q512_75, q512_76, q512_77, q512_78, q512_79,
    q512_80, q512_81, q512_82, q512_83, q512_84, q512_85, q512_86, q512_87,
    q512_88, q512_89, q512_90, q512_91, q512_92, q512_93, q512_94, q512_95,
    q512_96, q512_97, q512_98, q512_99, q512_100, q512_101, q512_102, q512_103,
    q512_104, q512_105, q512_106, q512_107, q512_108, q512_109, q512_110, q512_111,
    q512_112, q512_113, q512_114, q512_115, q512_116, q512_117, q512_118, q512_119,
    q512_120, q512_121, q512_122, q512_123, q512_124, q512_125, q512_126, q512_127,
    q512_128, q512_129, q512_130, q512_131, q512_132, q512_133, q512_134, q512_135,
    q512_136, q512_137, q512_138, q512_139, q512_140, q512_141, q512_142, q512_143,
    q512_144, q512_145, q512_146, q512_147, q512_148, q512_149, q512_150, q512_151,
    q512_152, q512_153, q512_154, q512_155, q512_156, q512_157, q512_158, q512_159,
    q512_160, q512_161, q512_162, q512_163, q512_164, q512_165, q512_166, q512_167,
    q512_168, q512_169, q512_170, q512_171, q512_172, q512_173, q512_174, q512_175,
    q512_176, q512_177, q512_178, q512_179, q512_180, q512_181, q512_182, q512_183,
    q512_184, q512_185, q512_186, q512_187, q512_188, q512_189, q512_190, q512_191,
    q512_192, q512_193, q512_194, q512_195, q512_196, q512_197, q512_198, q512_199,
    q512_200, q512_201, q512_202, q512_203, q512_204, q512_205, q512_206, q512_207,
    q512_208, q512_209, q512_210, q512_211, q512_212, q512_213, q512_214, q512_215,
    q512_216, q512_217, q512_218, q512_219, q512_220, q512_221, q512_222, q512_223,
    q512_224, q512_225, q512_226, q512_227, q512_228, q512_229, q512_230, q512_231,
    q512_232, q512_233, q512_234, q512_235, q512_236, q512_237, q512_238, q512_239,
    q512_240, q512_241, q512_242, q512_243, q512_244, q512_245, q512_246, q512_247,
    q512_248, q512_249, q512_250, q512_251, q512_252, q512_253, q512_254, q512_255,
};

#define CHK_d256(I)                                                     \
    do {                                                                 \
        int want[8], got[8];                                          \
        for (int i = 0; i < 8; i++) {                                  \
            int s = i + ((I) & 7);                                         \
            want[i] = (s < 8) ? b[s] : a[s - 8];                      \
        }                                                                \
        __m256i r = _mm256_alignr_epi32(_mm256_loadu_si256((const __m256i *)a), _mm256_loadu_si256((const __m256i *)b), (I));                            \
        _mm256_storeu_si256((__m256i *)got, r);                                                     \
        CHECK(memcmp(got, want, sizeof want) == 0, "valignd256 imm=%d", (I)); \
    } while (0)
static void d256_0(const int *a, const int *b) { CHK_d256(0); }
static void d256_1(const int *a, const int *b) { CHK_d256(1); }
static void d256_2(const int *a, const int *b) { CHK_d256(2); }
static void d256_3(const int *a, const int *b) { CHK_d256(3); }
static void d256_4(const int *a, const int *b) { CHK_d256(4); }
static void d256_5(const int *a, const int *b) { CHK_d256(5); }
static void d256_6(const int *a, const int *b) { CHK_d256(6); }
static void d256_7(const int *a, const int *b) { CHK_d256(7); }
static void d256_8(const int *a, const int *b) { CHK_d256(8); }
static void d256_9(const int *a, const int *b) { CHK_d256(9); }
static void d256_10(const int *a, const int *b) { CHK_d256(10); }
static void d256_11(const int *a, const int *b) { CHK_d256(11); }
static void d256_12(const int *a, const int *b) { CHK_d256(12); }
static void d256_13(const int *a, const int *b) { CHK_d256(13); }
static void d256_14(const int *a, const int *b) { CHK_d256(14); }
static void d256_15(const int *a, const int *b) { CHK_d256(15); }
static void d256_16(const int *a, const int *b) { CHK_d256(16); }
static void d256_17(const int *a, const int *b) { CHK_d256(17); }
static void d256_18(const int *a, const int *b) { CHK_d256(18); }
static void d256_19(const int *a, const int *b) { CHK_d256(19); }
static void d256_20(const int *a, const int *b) { CHK_d256(20); }
static void d256_21(const int *a, const int *b) { CHK_d256(21); }
static void d256_22(const int *a, const int *b) { CHK_d256(22); }
static void d256_23(const int *a, const int *b) { CHK_d256(23); }
static void d256_24(const int *a, const int *b) { CHK_d256(24); }
static void d256_25(const int *a, const int *b) { CHK_d256(25); }
static void d256_26(const int *a, const int *b) { CHK_d256(26); }
static void d256_27(const int *a, const int *b) { CHK_d256(27); }
static void d256_28(const int *a, const int *b) { CHK_d256(28); }
static void d256_29(const int *a, const int *b) { CHK_d256(29); }
static void d256_30(const int *a, const int *b) { CHK_d256(30); }
static void d256_31(const int *a, const int *b) { CHK_d256(31); }
static void d256_32(const int *a, const int *b) { CHK_d256(32); }
static void d256_33(const int *a, const int *b) { CHK_d256(33); }
static void d256_34(const int *a, const int *b) { CHK_d256(34); }
static void d256_35(const int *a, const int *b) { CHK_d256(35); }
static void d256_36(const int *a, const int *b) { CHK_d256(36); }
static void d256_37(const int *a, const int *b) { CHK_d256(37); }
static void d256_38(const int *a, const int *b) { CHK_d256(38); }
static void d256_39(const int *a, const int *b) { CHK_d256(39); }
static void d256_40(const int *a, const int *b) { CHK_d256(40); }
static void d256_41(const int *a, const int *b) { CHK_d256(41); }
static void d256_42(const int *a, const int *b) { CHK_d256(42); }
static void d256_43(const int *a, const int *b) { CHK_d256(43); }
static void d256_44(const int *a, const int *b) { CHK_d256(44); }
static void d256_45(const int *a, const int *b) { CHK_d256(45); }
static void d256_46(const int *a, const int *b) { CHK_d256(46); }
static void d256_47(const int *a, const int *b) { CHK_d256(47); }
static void d256_48(const int *a, const int *b) { CHK_d256(48); }
static void d256_49(const int *a, const int *b) { CHK_d256(49); }
static void d256_50(const int *a, const int *b) { CHK_d256(50); }
static void d256_51(const int *a, const int *b) { CHK_d256(51); }
static void d256_52(const int *a, const int *b) { CHK_d256(52); }
static void d256_53(const int *a, const int *b) { CHK_d256(53); }
static void d256_54(const int *a, const int *b) { CHK_d256(54); }
static void d256_55(const int *a, const int *b) { CHK_d256(55); }
static void d256_56(const int *a, const int *b) { CHK_d256(56); }
static void d256_57(const int *a, const int *b) { CHK_d256(57); }
static void d256_58(const int *a, const int *b) { CHK_d256(58); }
static void d256_59(const int *a, const int *b) { CHK_d256(59); }
static void d256_60(const int *a, const int *b) { CHK_d256(60); }
static void d256_61(const int *a, const int *b) { CHK_d256(61); }
static void d256_62(const int *a, const int *b) { CHK_d256(62); }
static void d256_63(const int *a, const int *b) { CHK_d256(63); }
static void d256_64(const int *a, const int *b) { CHK_d256(64); }
static void d256_65(const int *a, const int *b) { CHK_d256(65); }
static void d256_66(const int *a, const int *b) { CHK_d256(66); }
static void d256_67(const int *a, const int *b) { CHK_d256(67); }
static void d256_68(const int *a, const int *b) { CHK_d256(68); }
static void d256_69(const int *a, const int *b) { CHK_d256(69); }
static void d256_70(const int *a, const int *b) { CHK_d256(70); }
static void d256_71(const int *a, const int *b) { CHK_d256(71); }
static void d256_72(const int *a, const int *b) { CHK_d256(72); }
static void d256_73(const int *a, const int *b) { CHK_d256(73); }
static void d256_74(const int *a, const int *b) { CHK_d256(74); }
static void d256_75(const int *a, const int *b) { CHK_d256(75); }
static void d256_76(const int *a, const int *b) { CHK_d256(76); }
static void d256_77(const int *a, const int *b) { CHK_d256(77); }
static void d256_78(const int *a, const int *b) { CHK_d256(78); }
static void d256_79(const int *a, const int *b) { CHK_d256(79); }
static void d256_80(const int *a, const int *b) { CHK_d256(80); }
static void d256_81(const int *a, const int *b) { CHK_d256(81); }
static void d256_82(const int *a, const int *b) { CHK_d256(82); }
static void d256_83(const int *a, const int *b) { CHK_d256(83); }
static void d256_84(const int *a, const int *b) { CHK_d256(84); }
static void d256_85(const int *a, const int *b) { CHK_d256(85); }
static void d256_86(const int *a, const int *b) { CHK_d256(86); }
static void d256_87(const int *a, const int *b) { CHK_d256(87); }
static void d256_88(const int *a, const int *b) { CHK_d256(88); }
static void d256_89(const int *a, const int *b) { CHK_d256(89); }
static void d256_90(const int *a, const int *b) { CHK_d256(90); }
static void d256_91(const int *a, const int *b) { CHK_d256(91); }
static void d256_92(const int *a, const int *b) { CHK_d256(92); }
static void d256_93(const int *a, const int *b) { CHK_d256(93); }
static void d256_94(const int *a, const int *b) { CHK_d256(94); }
static void d256_95(const int *a, const int *b) { CHK_d256(95); }
static void d256_96(const int *a, const int *b) { CHK_d256(96); }
static void d256_97(const int *a, const int *b) { CHK_d256(97); }
static void d256_98(const int *a, const int *b) { CHK_d256(98); }
static void d256_99(const int *a, const int *b) { CHK_d256(99); }
static void d256_100(const int *a, const int *b) { CHK_d256(100); }
static void d256_101(const int *a, const int *b) { CHK_d256(101); }
static void d256_102(const int *a, const int *b) { CHK_d256(102); }
static void d256_103(const int *a, const int *b) { CHK_d256(103); }
static void d256_104(const int *a, const int *b) { CHK_d256(104); }
static void d256_105(const int *a, const int *b) { CHK_d256(105); }
static void d256_106(const int *a, const int *b) { CHK_d256(106); }
static void d256_107(const int *a, const int *b) { CHK_d256(107); }
static void d256_108(const int *a, const int *b) { CHK_d256(108); }
static void d256_109(const int *a, const int *b) { CHK_d256(109); }
static void d256_110(const int *a, const int *b) { CHK_d256(110); }
static void d256_111(const int *a, const int *b) { CHK_d256(111); }
static void d256_112(const int *a, const int *b) { CHK_d256(112); }
static void d256_113(const int *a, const int *b) { CHK_d256(113); }
static void d256_114(const int *a, const int *b) { CHK_d256(114); }
static void d256_115(const int *a, const int *b) { CHK_d256(115); }
static void d256_116(const int *a, const int *b) { CHK_d256(116); }
static void d256_117(const int *a, const int *b) { CHK_d256(117); }
static void d256_118(const int *a, const int *b) { CHK_d256(118); }
static void d256_119(const int *a, const int *b) { CHK_d256(119); }
static void d256_120(const int *a, const int *b) { CHK_d256(120); }
static void d256_121(const int *a, const int *b) { CHK_d256(121); }
static void d256_122(const int *a, const int *b) { CHK_d256(122); }
static void d256_123(const int *a, const int *b) { CHK_d256(123); }
static void d256_124(const int *a, const int *b) { CHK_d256(124); }
static void d256_125(const int *a, const int *b) { CHK_d256(125); }
static void d256_126(const int *a, const int *b) { CHK_d256(126); }
static void d256_127(const int *a, const int *b) { CHK_d256(127); }
static void d256_128(const int *a, const int *b) { CHK_d256(128); }
static void d256_129(const int *a, const int *b) { CHK_d256(129); }
static void d256_130(const int *a, const int *b) { CHK_d256(130); }
static void d256_131(const int *a, const int *b) { CHK_d256(131); }
static void d256_132(const int *a, const int *b) { CHK_d256(132); }
static void d256_133(const int *a, const int *b) { CHK_d256(133); }
static void d256_134(const int *a, const int *b) { CHK_d256(134); }
static void d256_135(const int *a, const int *b) { CHK_d256(135); }
static void d256_136(const int *a, const int *b) { CHK_d256(136); }
static void d256_137(const int *a, const int *b) { CHK_d256(137); }
static void d256_138(const int *a, const int *b) { CHK_d256(138); }
static void d256_139(const int *a, const int *b) { CHK_d256(139); }
static void d256_140(const int *a, const int *b) { CHK_d256(140); }
static void d256_141(const int *a, const int *b) { CHK_d256(141); }
static void d256_142(const int *a, const int *b) { CHK_d256(142); }
static void d256_143(const int *a, const int *b) { CHK_d256(143); }
static void d256_144(const int *a, const int *b) { CHK_d256(144); }
static void d256_145(const int *a, const int *b) { CHK_d256(145); }
static void d256_146(const int *a, const int *b) { CHK_d256(146); }
static void d256_147(const int *a, const int *b) { CHK_d256(147); }
static void d256_148(const int *a, const int *b) { CHK_d256(148); }
static void d256_149(const int *a, const int *b) { CHK_d256(149); }
static void d256_150(const int *a, const int *b) { CHK_d256(150); }
static void d256_151(const int *a, const int *b) { CHK_d256(151); }
static void d256_152(const int *a, const int *b) { CHK_d256(152); }
static void d256_153(const int *a, const int *b) { CHK_d256(153); }
static void d256_154(const int *a, const int *b) { CHK_d256(154); }
static void d256_155(const int *a, const int *b) { CHK_d256(155); }
static void d256_156(const int *a, const int *b) { CHK_d256(156); }
static void d256_157(const int *a, const int *b) { CHK_d256(157); }
static void d256_158(const int *a, const int *b) { CHK_d256(158); }
static void d256_159(const int *a, const int *b) { CHK_d256(159); }
static void d256_160(const int *a, const int *b) { CHK_d256(160); }
static void d256_161(const int *a, const int *b) { CHK_d256(161); }
static void d256_162(const int *a, const int *b) { CHK_d256(162); }
static void d256_163(const int *a, const int *b) { CHK_d256(163); }
static void d256_164(const int *a, const int *b) { CHK_d256(164); }
static void d256_165(const int *a, const int *b) { CHK_d256(165); }
static void d256_166(const int *a, const int *b) { CHK_d256(166); }
static void d256_167(const int *a, const int *b) { CHK_d256(167); }
static void d256_168(const int *a, const int *b) { CHK_d256(168); }
static void d256_169(const int *a, const int *b) { CHK_d256(169); }
static void d256_170(const int *a, const int *b) { CHK_d256(170); }
static void d256_171(const int *a, const int *b) { CHK_d256(171); }
static void d256_172(const int *a, const int *b) { CHK_d256(172); }
static void d256_173(const int *a, const int *b) { CHK_d256(173); }
static void d256_174(const int *a, const int *b) { CHK_d256(174); }
static void d256_175(const int *a, const int *b) { CHK_d256(175); }
static void d256_176(const int *a, const int *b) { CHK_d256(176); }
static void d256_177(const int *a, const int *b) { CHK_d256(177); }
static void d256_178(const int *a, const int *b) { CHK_d256(178); }
static void d256_179(const int *a, const int *b) { CHK_d256(179); }
static void d256_180(const int *a, const int *b) { CHK_d256(180); }
static void d256_181(const int *a, const int *b) { CHK_d256(181); }
static void d256_182(const int *a, const int *b) { CHK_d256(182); }
static void d256_183(const int *a, const int *b) { CHK_d256(183); }
static void d256_184(const int *a, const int *b) { CHK_d256(184); }
static void d256_185(const int *a, const int *b) { CHK_d256(185); }
static void d256_186(const int *a, const int *b) { CHK_d256(186); }
static void d256_187(const int *a, const int *b) { CHK_d256(187); }
static void d256_188(const int *a, const int *b) { CHK_d256(188); }
static void d256_189(const int *a, const int *b) { CHK_d256(189); }
static void d256_190(const int *a, const int *b) { CHK_d256(190); }
static void d256_191(const int *a, const int *b) { CHK_d256(191); }
static void d256_192(const int *a, const int *b) { CHK_d256(192); }
static void d256_193(const int *a, const int *b) { CHK_d256(193); }
static void d256_194(const int *a, const int *b) { CHK_d256(194); }
static void d256_195(const int *a, const int *b) { CHK_d256(195); }
static void d256_196(const int *a, const int *b) { CHK_d256(196); }
static void d256_197(const int *a, const int *b) { CHK_d256(197); }
static void d256_198(const int *a, const int *b) { CHK_d256(198); }
static void d256_199(const int *a, const int *b) { CHK_d256(199); }
static void d256_200(const int *a, const int *b) { CHK_d256(200); }
static void d256_201(const int *a, const int *b) { CHK_d256(201); }
static void d256_202(const int *a, const int *b) { CHK_d256(202); }
static void d256_203(const int *a, const int *b) { CHK_d256(203); }
static void d256_204(const int *a, const int *b) { CHK_d256(204); }
static void d256_205(const int *a, const int *b) { CHK_d256(205); }
static void d256_206(const int *a, const int *b) { CHK_d256(206); }
static void d256_207(const int *a, const int *b) { CHK_d256(207); }
static void d256_208(const int *a, const int *b) { CHK_d256(208); }
static void d256_209(const int *a, const int *b) { CHK_d256(209); }
static void d256_210(const int *a, const int *b) { CHK_d256(210); }
static void d256_211(const int *a, const int *b) { CHK_d256(211); }
static void d256_212(const int *a, const int *b) { CHK_d256(212); }
static void d256_213(const int *a, const int *b) { CHK_d256(213); }
static void d256_214(const int *a, const int *b) { CHK_d256(214); }
static void d256_215(const int *a, const int *b) { CHK_d256(215); }
static void d256_216(const int *a, const int *b) { CHK_d256(216); }
static void d256_217(const int *a, const int *b) { CHK_d256(217); }
static void d256_218(const int *a, const int *b) { CHK_d256(218); }
static void d256_219(const int *a, const int *b) { CHK_d256(219); }
static void d256_220(const int *a, const int *b) { CHK_d256(220); }
static void d256_221(const int *a, const int *b) { CHK_d256(221); }
static void d256_222(const int *a, const int *b) { CHK_d256(222); }
static void d256_223(const int *a, const int *b) { CHK_d256(223); }
static void d256_224(const int *a, const int *b) { CHK_d256(224); }
static void d256_225(const int *a, const int *b) { CHK_d256(225); }
static void d256_226(const int *a, const int *b) { CHK_d256(226); }
static void d256_227(const int *a, const int *b) { CHK_d256(227); }
static void d256_228(const int *a, const int *b) { CHK_d256(228); }
static void d256_229(const int *a, const int *b) { CHK_d256(229); }
static void d256_230(const int *a, const int *b) { CHK_d256(230); }
static void d256_231(const int *a, const int *b) { CHK_d256(231); }
static void d256_232(const int *a, const int *b) { CHK_d256(232); }
static void d256_233(const int *a, const int *b) { CHK_d256(233); }
static void d256_234(const int *a, const int *b) { CHK_d256(234); }
static void d256_235(const int *a, const int *b) { CHK_d256(235); }
static void d256_236(const int *a, const int *b) { CHK_d256(236); }
static void d256_237(const int *a, const int *b) { CHK_d256(237); }
static void d256_238(const int *a, const int *b) { CHK_d256(238); }
static void d256_239(const int *a, const int *b) { CHK_d256(239); }
static void d256_240(const int *a, const int *b) { CHK_d256(240); }
static void d256_241(const int *a, const int *b) { CHK_d256(241); }
static void d256_242(const int *a, const int *b) { CHK_d256(242); }
static void d256_243(const int *a, const int *b) { CHK_d256(243); }
static void d256_244(const int *a, const int *b) { CHK_d256(244); }
static void d256_245(const int *a, const int *b) { CHK_d256(245); }
static void d256_246(const int *a, const int *b) { CHK_d256(246); }
static void d256_247(const int *a, const int *b) { CHK_d256(247); }
static void d256_248(const int *a, const int *b) { CHK_d256(248); }
static void d256_249(const int *a, const int *b) { CHK_d256(249); }
static void d256_250(const int *a, const int *b) { CHK_d256(250); }
static void d256_251(const int *a, const int *b) { CHK_d256(251); }
static void d256_252(const int *a, const int *b) { CHK_d256(252); }
static void d256_253(const int *a, const int *b) { CHK_d256(253); }
static void d256_254(const int *a, const int *b) { CHK_d256(254); }
static void d256_255(const int *a, const int *b) { CHK_d256(255); }
static void (*const d256_tab[256])(const int *, const int *) = {
    d256_0, d256_1, d256_2, d256_3, d256_4, d256_5, d256_6, d256_7,
    d256_8, d256_9, d256_10, d256_11, d256_12, d256_13, d256_14, d256_15,
    d256_16, d256_17, d256_18, d256_19, d256_20, d256_21, d256_22, d256_23,
    d256_24, d256_25, d256_26, d256_27, d256_28, d256_29, d256_30, d256_31,
    d256_32, d256_33, d256_34, d256_35, d256_36, d256_37, d256_38, d256_39,
    d256_40, d256_41, d256_42, d256_43, d256_44, d256_45, d256_46, d256_47,
    d256_48, d256_49, d256_50, d256_51, d256_52, d256_53, d256_54, d256_55,
    d256_56, d256_57, d256_58, d256_59, d256_60, d256_61, d256_62, d256_63,
    d256_64, d256_65, d256_66, d256_67, d256_68, d256_69, d256_70, d256_71,
    d256_72, d256_73, d256_74, d256_75, d256_76, d256_77, d256_78, d256_79,
    d256_80, d256_81, d256_82, d256_83, d256_84, d256_85, d256_86, d256_87,
    d256_88, d256_89, d256_90, d256_91, d256_92, d256_93, d256_94, d256_95,
    d256_96, d256_97, d256_98, d256_99, d256_100, d256_101, d256_102, d256_103,
    d256_104, d256_105, d256_106, d256_107, d256_108, d256_109, d256_110, d256_111,
    d256_112, d256_113, d256_114, d256_115, d256_116, d256_117, d256_118, d256_119,
    d256_120, d256_121, d256_122, d256_123, d256_124, d256_125, d256_126, d256_127,
    d256_128, d256_129, d256_130, d256_131, d256_132, d256_133, d256_134, d256_135,
    d256_136, d256_137, d256_138, d256_139, d256_140, d256_141, d256_142, d256_143,
    d256_144, d256_145, d256_146, d256_147, d256_148, d256_149, d256_150, d256_151,
    d256_152, d256_153, d256_154, d256_155, d256_156, d256_157, d256_158, d256_159,
    d256_160, d256_161, d256_162, d256_163, d256_164, d256_165, d256_166, d256_167,
    d256_168, d256_169, d256_170, d256_171, d256_172, d256_173, d256_174, d256_175,
    d256_176, d256_177, d256_178, d256_179, d256_180, d256_181, d256_182, d256_183,
    d256_184, d256_185, d256_186, d256_187, d256_188, d256_189, d256_190, d256_191,
    d256_192, d256_193, d256_194, d256_195, d256_196, d256_197, d256_198, d256_199,
    d256_200, d256_201, d256_202, d256_203, d256_204, d256_205, d256_206, d256_207,
    d256_208, d256_209, d256_210, d256_211, d256_212, d256_213, d256_214, d256_215,
    d256_216, d256_217, d256_218, d256_219, d256_220, d256_221, d256_222, d256_223,
    d256_224, d256_225, d256_226, d256_227, d256_228, d256_229, d256_230, d256_231,
    d256_232, d256_233, d256_234, d256_235, d256_236, d256_237, d256_238, d256_239,
    d256_240, d256_241, d256_242, d256_243, d256_244, d256_245, d256_246, d256_247,
    d256_248, d256_249, d256_250, d256_251, d256_252, d256_253, d256_254, d256_255,
};

#define CHK_q256(I)                                                     \
    do {                                                                 \
        long long want[4], got[4];                                          \
        for (int i = 0; i < 4; i++) {                                  \
            int s = i + ((I) & 3);                                         \
            want[i] = (s < 4) ? b[s] : a[s - 4];                      \
        }                                                                \
        __m256i r = _mm256_alignr_epi64(_mm256_loadu_si256((const __m256i *)a), _mm256_loadu_si256((const __m256i *)b), (I));                            \
        _mm256_storeu_si256((__m256i *)got, r);                                                     \
        CHECK(memcmp(got, want, sizeof want) == 0, "valignq256 imm=%d", (I)); \
    } while (0)
static void q256_0(const long long *a, const long long *b) { CHK_q256(0); }
static void q256_1(const long long *a, const long long *b) { CHK_q256(1); }
static void q256_2(const long long *a, const long long *b) { CHK_q256(2); }
static void q256_3(const long long *a, const long long *b) { CHK_q256(3); }
static void q256_4(const long long *a, const long long *b) { CHK_q256(4); }
static void q256_5(const long long *a, const long long *b) { CHK_q256(5); }
static void q256_6(const long long *a, const long long *b) { CHK_q256(6); }
static void q256_7(const long long *a, const long long *b) { CHK_q256(7); }
static void q256_8(const long long *a, const long long *b) { CHK_q256(8); }
static void q256_9(const long long *a, const long long *b) { CHK_q256(9); }
static void q256_10(const long long *a, const long long *b) { CHK_q256(10); }
static void q256_11(const long long *a, const long long *b) { CHK_q256(11); }
static void q256_12(const long long *a, const long long *b) { CHK_q256(12); }
static void q256_13(const long long *a, const long long *b) { CHK_q256(13); }
static void q256_14(const long long *a, const long long *b) { CHK_q256(14); }
static void q256_15(const long long *a, const long long *b) { CHK_q256(15); }
static void q256_16(const long long *a, const long long *b) { CHK_q256(16); }
static void q256_17(const long long *a, const long long *b) { CHK_q256(17); }
static void q256_18(const long long *a, const long long *b) { CHK_q256(18); }
static void q256_19(const long long *a, const long long *b) { CHK_q256(19); }
static void q256_20(const long long *a, const long long *b) { CHK_q256(20); }
static void q256_21(const long long *a, const long long *b) { CHK_q256(21); }
static void q256_22(const long long *a, const long long *b) { CHK_q256(22); }
static void q256_23(const long long *a, const long long *b) { CHK_q256(23); }
static void q256_24(const long long *a, const long long *b) { CHK_q256(24); }
static void q256_25(const long long *a, const long long *b) { CHK_q256(25); }
static void q256_26(const long long *a, const long long *b) { CHK_q256(26); }
static void q256_27(const long long *a, const long long *b) { CHK_q256(27); }
static void q256_28(const long long *a, const long long *b) { CHK_q256(28); }
static void q256_29(const long long *a, const long long *b) { CHK_q256(29); }
static void q256_30(const long long *a, const long long *b) { CHK_q256(30); }
static void q256_31(const long long *a, const long long *b) { CHK_q256(31); }
static void q256_32(const long long *a, const long long *b) { CHK_q256(32); }
static void q256_33(const long long *a, const long long *b) { CHK_q256(33); }
static void q256_34(const long long *a, const long long *b) { CHK_q256(34); }
static void q256_35(const long long *a, const long long *b) { CHK_q256(35); }
static void q256_36(const long long *a, const long long *b) { CHK_q256(36); }
static void q256_37(const long long *a, const long long *b) { CHK_q256(37); }
static void q256_38(const long long *a, const long long *b) { CHK_q256(38); }
static void q256_39(const long long *a, const long long *b) { CHK_q256(39); }
static void q256_40(const long long *a, const long long *b) { CHK_q256(40); }
static void q256_41(const long long *a, const long long *b) { CHK_q256(41); }
static void q256_42(const long long *a, const long long *b) { CHK_q256(42); }
static void q256_43(const long long *a, const long long *b) { CHK_q256(43); }
static void q256_44(const long long *a, const long long *b) { CHK_q256(44); }
static void q256_45(const long long *a, const long long *b) { CHK_q256(45); }
static void q256_46(const long long *a, const long long *b) { CHK_q256(46); }
static void q256_47(const long long *a, const long long *b) { CHK_q256(47); }
static void q256_48(const long long *a, const long long *b) { CHK_q256(48); }
static void q256_49(const long long *a, const long long *b) { CHK_q256(49); }
static void q256_50(const long long *a, const long long *b) { CHK_q256(50); }
static void q256_51(const long long *a, const long long *b) { CHK_q256(51); }
static void q256_52(const long long *a, const long long *b) { CHK_q256(52); }
static void q256_53(const long long *a, const long long *b) { CHK_q256(53); }
static void q256_54(const long long *a, const long long *b) { CHK_q256(54); }
static void q256_55(const long long *a, const long long *b) { CHK_q256(55); }
static void q256_56(const long long *a, const long long *b) { CHK_q256(56); }
static void q256_57(const long long *a, const long long *b) { CHK_q256(57); }
static void q256_58(const long long *a, const long long *b) { CHK_q256(58); }
static void q256_59(const long long *a, const long long *b) { CHK_q256(59); }
static void q256_60(const long long *a, const long long *b) { CHK_q256(60); }
static void q256_61(const long long *a, const long long *b) { CHK_q256(61); }
static void q256_62(const long long *a, const long long *b) { CHK_q256(62); }
static void q256_63(const long long *a, const long long *b) { CHK_q256(63); }
static void q256_64(const long long *a, const long long *b) { CHK_q256(64); }
static void q256_65(const long long *a, const long long *b) { CHK_q256(65); }
static void q256_66(const long long *a, const long long *b) { CHK_q256(66); }
static void q256_67(const long long *a, const long long *b) { CHK_q256(67); }
static void q256_68(const long long *a, const long long *b) { CHK_q256(68); }
static void q256_69(const long long *a, const long long *b) { CHK_q256(69); }
static void q256_70(const long long *a, const long long *b) { CHK_q256(70); }
static void q256_71(const long long *a, const long long *b) { CHK_q256(71); }
static void q256_72(const long long *a, const long long *b) { CHK_q256(72); }
static void q256_73(const long long *a, const long long *b) { CHK_q256(73); }
static void q256_74(const long long *a, const long long *b) { CHK_q256(74); }
static void q256_75(const long long *a, const long long *b) { CHK_q256(75); }
static void q256_76(const long long *a, const long long *b) { CHK_q256(76); }
static void q256_77(const long long *a, const long long *b) { CHK_q256(77); }
static void q256_78(const long long *a, const long long *b) { CHK_q256(78); }
static void q256_79(const long long *a, const long long *b) { CHK_q256(79); }
static void q256_80(const long long *a, const long long *b) { CHK_q256(80); }
static void q256_81(const long long *a, const long long *b) { CHK_q256(81); }
static void q256_82(const long long *a, const long long *b) { CHK_q256(82); }
static void q256_83(const long long *a, const long long *b) { CHK_q256(83); }
static void q256_84(const long long *a, const long long *b) { CHK_q256(84); }
static void q256_85(const long long *a, const long long *b) { CHK_q256(85); }
static void q256_86(const long long *a, const long long *b) { CHK_q256(86); }
static void q256_87(const long long *a, const long long *b) { CHK_q256(87); }
static void q256_88(const long long *a, const long long *b) { CHK_q256(88); }
static void q256_89(const long long *a, const long long *b) { CHK_q256(89); }
static void q256_90(const long long *a, const long long *b) { CHK_q256(90); }
static void q256_91(const long long *a, const long long *b) { CHK_q256(91); }
static void q256_92(const long long *a, const long long *b) { CHK_q256(92); }
static void q256_93(const long long *a, const long long *b) { CHK_q256(93); }
static void q256_94(const long long *a, const long long *b) { CHK_q256(94); }
static void q256_95(const long long *a, const long long *b) { CHK_q256(95); }
static void q256_96(const long long *a, const long long *b) { CHK_q256(96); }
static void q256_97(const long long *a, const long long *b) { CHK_q256(97); }
static void q256_98(const long long *a, const long long *b) { CHK_q256(98); }
static void q256_99(const long long *a, const long long *b) { CHK_q256(99); }
static void q256_100(const long long *a, const long long *b) { CHK_q256(100); }
static void q256_101(const long long *a, const long long *b) { CHK_q256(101); }
static void q256_102(const long long *a, const long long *b) { CHK_q256(102); }
static void q256_103(const long long *a, const long long *b) { CHK_q256(103); }
static void q256_104(const long long *a, const long long *b) { CHK_q256(104); }
static void q256_105(const long long *a, const long long *b) { CHK_q256(105); }
static void q256_106(const long long *a, const long long *b) { CHK_q256(106); }
static void q256_107(const long long *a, const long long *b) { CHK_q256(107); }
static void q256_108(const long long *a, const long long *b) { CHK_q256(108); }
static void q256_109(const long long *a, const long long *b) { CHK_q256(109); }
static void q256_110(const long long *a, const long long *b) { CHK_q256(110); }
static void q256_111(const long long *a, const long long *b) { CHK_q256(111); }
static void q256_112(const long long *a, const long long *b) { CHK_q256(112); }
static void q256_113(const long long *a, const long long *b) { CHK_q256(113); }
static void q256_114(const long long *a, const long long *b) { CHK_q256(114); }
static void q256_115(const long long *a, const long long *b) { CHK_q256(115); }
static void q256_116(const long long *a, const long long *b) { CHK_q256(116); }
static void q256_117(const long long *a, const long long *b) { CHK_q256(117); }
static void q256_118(const long long *a, const long long *b) { CHK_q256(118); }
static void q256_119(const long long *a, const long long *b) { CHK_q256(119); }
static void q256_120(const long long *a, const long long *b) { CHK_q256(120); }
static void q256_121(const long long *a, const long long *b) { CHK_q256(121); }
static void q256_122(const long long *a, const long long *b) { CHK_q256(122); }
static void q256_123(const long long *a, const long long *b) { CHK_q256(123); }
static void q256_124(const long long *a, const long long *b) { CHK_q256(124); }
static void q256_125(const long long *a, const long long *b) { CHK_q256(125); }
static void q256_126(const long long *a, const long long *b) { CHK_q256(126); }
static void q256_127(const long long *a, const long long *b) { CHK_q256(127); }
static void q256_128(const long long *a, const long long *b) { CHK_q256(128); }
static void q256_129(const long long *a, const long long *b) { CHK_q256(129); }
static void q256_130(const long long *a, const long long *b) { CHK_q256(130); }
static void q256_131(const long long *a, const long long *b) { CHK_q256(131); }
static void q256_132(const long long *a, const long long *b) { CHK_q256(132); }
static void q256_133(const long long *a, const long long *b) { CHK_q256(133); }
static void q256_134(const long long *a, const long long *b) { CHK_q256(134); }
static void q256_135(const long long *a, const long long *b) { CHK_q256(135); }
static void q256_136(const long long *a, const long long *b) { CHK_q256(136); }
static void q256_137(const long long *a, const long long *b) { CHK_q256(137); }
static void q256_138(const long long *a, const long long *b) { CHK_q256(138); }
static void q256_139(const long long *a, const long long *b) { CHK_q256(139); }
static void q256_140(const long long *a, const long long *b) { CHK_q256(140); }
static void q256_141(const long long *a, const long long *b) { CHK_q256(141); }
static void q256_142(const long long *a, const long long *b) { CHK_q256(142); }
static void q256_143(const long long *a, const long long *b) { CHK_q256(143); }
static void q256_144(const long long *a, const long long *b) { CHK_q256(144); }
static void q256_145(const long long *a, const long long *b) { CHK_q256(145); }
static void q256_146(const long long *a, const long long *b) { CHK_q256(146); }
static void q256_147(const long long *a, const long long *b) { CHK_q256(147); }
static void q256_148(const long long *a, const long long *b) { CHK_q256(148); }
static void q256_149(const long long *a, const long long *b) { CHK_q256(149); }
static void q256_150(const long long *a, const long long *b) { CHK_q256(150); }
static void q256_151(const long long *a, const long long *b) { CHK_q256(151); }
static void q256_152(const long long *a, const long long *b) { CHK_q256(152); }
static void q256_153(const long long *a, const long long *b) { CHK_q256(153); }
static void q256_154(const long long *a, const long long *b) { CHK_q256(154); }
static void q256_155(const long long *a, const long long *b) { CHK_q256(155); }
static void q256_156(const long long *a, const long long *b) { CHK_q256(156); }
static void q256_157(const long long *a, const long long *b) { CHK_q256(157); }
static void q256_158(const long long *a, const long long *b) { CHK_q256(158); }
static void q256_159(const long long *a, const long long *b) { CHK_q256(159); }
static void q256_160(const long long *a, const long long *b) { CHK_q256(160); }
static void q256_161(const long long *a, const long long *b) { CHK_q256(161); }
static void q256_162(const long long *a, const long long *b) { CHK_q256(162); }
static void q256_163(const long long *a, const long long *b) { CHK_q256(163); }
static void q256_164(const long long *a, const long long *b) { CHK_q256(164); }
static void q256_165(const long long *a, const long long *b) { CHK_q256(165); }
static void q256_166(const long long *a, const long long *b) { CHK_q256(166); }
static void q256_167(const long long *a, const long long *b) { CHK_q256(167); }
static void q256_168(const long long *a, const long long *b) { CHK_q256(168); }
static void q256_169(const long long *a, const long long *b) { CHK_q256(169); }
static void q256_170(const long long *a, const long long *b) { CHK_q256(170); }
static void q256_171(const long long *a, const long long *b) { CHK_q256(171); }
static void q256_172(const long long *a, const long long *b) { CHK_q256(172); }
static void q256_173(const long long *a, const long long *b) { CHK_q256(173); }
static void q256_174(const long long *a, const long long *b) { CHK_q256(174); }
static void q256_175(const long long *a, const long long *b) { CHK_q256(175); }
static void q256_176(const long long *a, const long long *b) { CHK_q256(176); }
static void q256_177(const long long *a, const long long *b) { CHK_q256(177); }
static void q256_178(const long long *a, const long long *b) { CHK_q256(178); }
static void q256_179(const long long *a, const long long *b) { CHK_q256(179); }
static void q256_180(const long long *a, const long long *b) { CHK_q256(180); }
static void q256_181(const long long *a, const long long *b) { CHK_q256(181); }
static void q256_182(const long long *a, const long long *b) { CHK_q256(182); }
static void q256_183(const long long *a, const long long *b) { CHK_q256(183); }
static void q256_184(const long long *a, const long long *b) { CHK_q256(184); }
static void q256_185(const long long *a, const long long *b) { CHK_q256(185); }
static void q256_186(const long long *a, const long long *b) { CHK_q256(186); }
static void q256_187(const long long *a, const long long *b) { CHK_q256(187); }
static void q256_188(const long long *a, const long long *b) { CHK_q256(188); }
static void q256_189(const long long *a, const long long *b) { CHK_q256(189); }
static void q256_190(const long long *a, const long long *b) { CHK_q256(190); }
static void q256_191(const long long *a, const long long *b) { CHK_q256(191); }
static void q256_192(const long long *a, const long long *b) { CHK_q256(192); }
static void q256_193(const long long *a, const long long *b) { CHK_q256(193); }
static void q256_194(const long long *a, const long long *b) { CHK_q256(194); }
static void q256_195(const long long *a, const long long *b) { CHK_q256(195); }
static void q256_196(const long long *a, const long long *b) { CHK_q256(196); }
static void q256_197(const long long *a, const long long *b) { CHK_q256(197); }
static void q256_198(const long long *a, const long long *b) { CHK_q256(198); }
static void q256_199(const long long *a, const long long *b) { CHK_q256(199); }
static void q256_200(const long long *a, const long long *b) { CHK_q256(200); }
static void q256_201(const long long *a, const long long *b) { CHK_q256(201); }
static void q256_202(const long long *a, const long long *b) { CHK_q256(202); }
static void q256_203(const long long *a, const long long *b) { CHK_q256(203); }
static void q256_204(const long long *a, const long long *b) { CHK_q256(204); }
static void q256_205(const long long *a, const long long *b) { CHK_q256(205); }
static void q256_206(const long long *a, const long long *b) { CHK_q256(206); }
static void q256_207(const long long *a, const long long *b) { CHK_q256(207); }
static void q256_208(const long long *a, const long long *b) { CHK_q256(208); }
static void q256_209(const long long *a, const long long *b) { CHK_q256(209); }
static void q256_210(const long long *a, const long long *b) { CHK_q256(210); }
static void q256_211(const long long *a, const long long *b) { CHK_q256(211); }
static void q256_212(const long long *a, const long long *b) { CHK_q256(212); }
static void q256_213(const long long *a, const long long *b) { CHK_q256(213); }
static void q256_214(const long long *a, const long long *b) { CHK_q256(214); }
static void q256_215(const long long *a, const long long *b) { CHK_q256(215); }
static void q256_216(const long long *a, const long long *b) { CHK_q256(216); }
static void q256_217(const long long *a, const long long *b) { CHK_q256(217); }
static void q256_218(const long long *a, const long long *b) { CHK_q256(218); }
static void q256_219(const long long *a, const long long *b) { CHK_q256(219); }
static void q256_220(const long long *a, const long long *b) { CHK_q256(220); }
static void q256_221(const long long *a, const long long *b) { CHK_q256(221); }
static void q256_222(const long long *a, const long long *b) { CHK_q256(222); }
static void q256_223(const long long *a, const long long *b) { CHK_q256(223); }
static void q256_224(const long long *a, const long long *b) { CHK_q256(224); }
static void q256_225(const long long *a, const long long *b) { CHK_q256(225); }
static void q256_226(const long long *a, const long long *b) { CHK_q256(226); }
static void q256_227(const long long *a, const long long *b) { CHK_q256(227); }
static void q256_228(const long long *a, const long long *b) { CHK_q256(228); }
static void q256_229(const long long *a, const long long *b) { CHK_q256(229); }
static void q256_230(const long long *a, const long long *b) { CHK_q256(230); }
static void q256_231(const long long *a, const long long *b) { CHK_q256(231); }
static void q256_232(const long long *a, const long long *b) { CHK_q256(232); }
static void q256_233(const long long *a, const long long *b) { CHK_q256(233); }
static void q256_234(const long long *a, const long long *b) { CHK_q256(234); }
static void q256_235(const long long *a, const long long *b) { CHK_q256(235); }
static void q256_236(const long long *a, const long long *b) { CHK_q256(236); }
static void q256_237(const long long *a, const long long *b) { CHK_q256(237); }
static void q256_238(const long long *a, const long long *b) { CHK_q256(238); }
static void q256_239(const long long *a, const long long *b) { CHK_q256(239); }
static void q256_240(const long long *a, const long long *b) { CHK_q256(240); }
static void q256_241(const long long *a, const long long *b) { CHK_q256(241); }
static void q256_242(const long long *a, const long long *b) { CHK_q256(242); }
static void q256_243(const long long *a, const long long *b) { CHK_q256(243); }
static void q256_244(const long long *a, const long long *b) { CHK_q256(244); }
static void q256_245(const long long *a, const long long *b) { CHK_q256(245); }
static void q256_246(const long long *a, const long long *b) { CHK_q256(246); }
static void q256_247(const long long *a, const long long *b) { CHK_q256(247); }
static void q256_248(const long long *a, const long long *b) { CHK_q256(248); }
static void q256_249(const long long *a, const long long *b) { CHK_q256(249); }
static void q256_250(const long long *a, const long long *b) { CHK_q256(250); }
static void q256_251(const long long *a, const long long *b) { CHK_q256(251); }
static void q256_252(const long long *a, const long long *b) { CHK_q256(252); }
static void q256_253(const long long *a, const long long *b) { CHK_q256(253); }
static void q256_254(const long long *a, const long long *b) { CHK_q256(254); }
static void q256_255(const long long *a, const long long *b) { CHK_q256(255); }
static void (*const q256_tab[256])(const long long *, const long long *) = {
    q256_0, q256_1, q256_2, q256_3, q256_4, q256_5, q256_6, q256_7,
    q256_8, q256_9, q256_10, q256_11, q256_12, q256_13, q256_14, q256_15,
    q256_16, q256_17, q256_18, q256_19, q256_20, q256_21, q256_22, q256_23,
    q256_24, q256_25, q256_26, q256_27, q256_28, q256_29, q256_30, q256_31,
    q256_32, q256_33, q256_34, q256_35, q256_36, q256_37, q256_38, q256_39,
    q256_40, q256_41, q256_42, q256_43, q256_44, q256_45, q256_46, q256_47,
    q256_48, q256_49, q256_50, q256_51, q256_52, q256_53, q256_54, q256_55,
    q256_56, q256_57, q256_58, q256_59, q256_60, q256_61, q256_62, q256_63,
    q256_64, q256_65, q256_66, q256_67, q256_68, q256_69, q256_70, q256_71,
    q256_72, q256_73, q256_74, q256_75, q256_76, q256_77, q256_78, q256_79,
    q256_80, q256_81, q256_82, q256_83, q256_84, q256_85, q256_86, q256_87,
    q256_88, q256_89, q256_90, q256_91, q256_92, q256_93, q256_94, q256_95,
    q256_96, q256_97, q256_98, q256_99, q256_100, q256_101, q256_102, q256_103,
    q256_104, q256_105, q256_106, q256_107, q256_108, q256_109, q256_110, q256_111,
    q256_112, q256_113, q256_114, q256_115, q256_116, q256_117, q256_118, q256_119,
    q256_120, q256_121, q256_122, q256_123, q256_124, q256_125, q256_126, q256_127,
    q256_128, q256_129, q256_130, q256_131, q256_132, q256_133, q256_134, q256_135,
    q256_136, q256_137, q256_138, q256_139, q256_140, q256_141, q256_142, q256_143,
    q256_144, q256_145, q256_146, q256_147, q256_148, q256_149, q256_150, q256_151,
    q256_152, q256_153, q256_154, q256_155, q256_156, q256_157, q256_158, q256_159,
    q256_160, q256_161, q256_162, q256_163, q256_164, q256_165, q256_166, q256_167,
    q256_168, q256_169, q256_170, q256_171, q256_172, q256_173, q256_174, q256_175,
    q256_176, q256_177, q256_178, q256_179, q256_180, q256_181, q256_182, q256_183,
    q256_184, q256_185, q256_186, q256_187, q256_188, q256_189, q256_190, q256_191,
    q256_192, q256_193, q256_194, q256_195, q256_196, q256_197, q256_198, q256_199,
    q256_200, q256_201, q256_202, q256_203, q256_204, q256_205, q256_206, q256_207,
    q256_208, q256_209, q256_210, q256_211, q256_212, q256_213, q256_214, q256_215,
    q256_216, q256_217, q256_218, q256_219, q256_220, q256_221, q256_222, q256_223,
    q256_224, q256_225, q256_226, q256_227, q256_228, q256_229, q256_230, q256_231,
    q256_232, q256_233, q256_234, q256_235, q256_236, q256_237, q256_238, q256_239,
    q256_240, q256_241, q256_242, q256_243, q256_244, q256_245, q256_246, q256_247,
    q256_248, q256_249, q256_250, q256_251, q256_252, q256_253, q256_254, q256_255,
};

static void check_blend(void)
{
    int a[16], w[16], want[16], got[16];
    long long al[8], wl[8], wantl[8], gotl[8];
    for (int i = 0; i < 16; i++) { a[i] = i; w[i] = -100 - i; }
    for (int i = 0; i < 8; i++) { al[i] = i; wl[i] = -100 - i; }
    static const unsigned masks16[] = {0x0000u, 0xffffu, 0xaaaau, 0x5555u,
                                       0x0001u, 0x8000u, 0x00ffu, 0xff00u,
                                       0x0f0fu, 0x3c3cu};
    for (unsigned mi = 0; mi < sizeof masks16 / sizeof masks16[0]; mi++) {
        unsigned k = masks16[mi];
        for (int i = 0; i < 16; i++) want[i] = (k >> i) & 1 ? w[i] : a[i];
        __m512i va = _mm512_loadu_si512(a), vw = _mm512_loadu_si512(w);
        _mm512_storeu_si512(got, _mm512_mask_blend_epi32((__mmask16)k, va, vw));
        CHECK(memcmp(got, want, sizeof want) == 0, "blend_epi32 mask %#x", k);
    }
    static const unsigned masks8[] = {0x00u, 0xffu, 0xaau, 0x55u, 0x01u,
                                      0x80u, 0x0fu, 0xf0u};
    for (unsigned mi = 0; mi < sizeof masks8 / sizeof masks8[0]; mi++) {
        unsigned k = masks8[mi];
        for (int i = 0; i < 8; i++) wantl[i] = (k >> i) & 1 ? wl[i] : al[i];
        __m512i va = _mm512_loadu_si512(al), vw = _mm512_loadu_si512(wl);
        _mm512_storeu_si512(gotl, _mm512_mask_blend_epi64((__mmask8)k, va, vw));
        CHECK(memcmp(gotl, wantl, sizeof wantl) == 0, "blend_epi64 mask %#x", k);
    }
}

int main(void)
{
    /* The AVX-512 lowering runs only where the host has these features; a
     * host without them reports a skip, the same convention as the other
     * runtime AVX-512 tests. */
    __builtin_cpu_init();
    if (!__builtin_cpu_supports("avx512f") || !__builtin_cpu_supports("avx512bw") || !__builtin_cpu_supports("avx512vl")) {
        printf("SKIP host lacks AVX-512F AVX-512BW AVX-512VL\n");
        return 0;
    }
    int a32[16], b32[16];
    long long a64[8], b64[8];
    for (int i = 0; i < 16; i++) { a32[i] = 1000 + i; b32[i] = -2000 - i; }
    for (int i = 0; i < 8; i++) { a64[i] = 1000000LL + i; b64[i] = -2000000LL - i; }
    for (int imm = 0; imm < 256; imm++) {
        d512_tab[imm](a32, b32);
        q512_tab[imm](a64, b64);
        d256_tab[imm](a32, b32);
        q256_tab[imm](a64, b64);
    }
    check_blend();
    if (failures) {
        printf("%d check(s) failed\\n", failures);
        return 1;
    }
    printf("pr1238 align/blend: all checks passed\\n");
    return 0;
}
