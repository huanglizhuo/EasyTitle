# 视频标题作为翻译背景：对比结果

结论：**不采用**。没有改代码。

55 句，译文有差异 37 句：变好 4，变差 6，说不上好坏 27。采用条件是变好不少于变差的 3 倍，差得很远。译文里没有出现标题内容。

## 做法

- 模型：本机的 Hy-MT3-1.8B Q8_0，仓库 `.local/bin/llama-server`，参数与 `crates/core/src/translate.rs` 相同（温度 0）。
- 字幕：`.local/spike/phase2/out/` 里三段各 60 秒的识别结果（识别错误原样保留），目标语言简体中文。标题取自 `.local/spike/browser/yt-precheck.json`。
- 分句、背景（前两句、30 秒内）、背景提示词和单句重试，按 `pipeline.rs` 与 `translate.rs` 的规则在脚本里复现，不是经过程序本身。
- A 是现有背景；B 是标题加现有背景。第一句没有前文时，A 走单句提示词，B 走只含标题的背景提示词。

| 样本 | 句数 | 标题 |
| --- | --- | --- |
| yt-en | 11 | Transforming healthcare for children and their families: Doug Dietz at TEDxSanJoseCA 2012 |
| yt-ja | 30 | 「日本語で日本人と話せてよかった...!」日本語ペラペラ外国人のエミリーさんに言語学習のコツや日本の印象、驚いたことを聞いてみた!【外国人インタビュー】【海外の反応】 |
| yt-ko | 14 | [음질 개선판] 이상일 감독 x 봉준호 감독 대담 영상 공개! [국보] 절찬상영중 |

## 怎么判的

由实现者一人对照识别出的原文判断，没有盲评，没有第二人复核。只有意思更准或更错、多了或少了内容、句子不通，才算好或差；语气词、同义词算“平”。原文本身识别错了、两边都错的，也算“平”。即使换一个更宽松的人来判，4 对 6 离 3 倍仍很远。

样本只有三段、共 3 分钟，只测了译成中文。

## 有差异的句子

| 句 | 原文 | A 现有背景 | B 加标题 | 判断 |
| --- | --- | --- | --- | --- |
| yt-en 1 | I thought I'd start with this, which is kind of the a little bit of the thread or the kind of the heartbeat of, of my story today. | 我想我会从这一点开始，这算是今天故事的一点点脉络，或者说它的脉搏。 | 我想先从这一点开始讲，这算是我今天演讲的脉络或核心要点。 | 平：语气或用词差别 |
| yt-en 2 | And you've heard a lot about the design thinking and the design process that a lot of these folks have gone through, very powerful tools. | 而且你肯定听说过设计思维以及很多人都经历过的设计流程，这些都是非常强大的工具。 | 而且，你们已经听过很多关于设计思维以及很多人所经历过的设计流程的内容了，这些都是非常强大的工具。 | 好：“你们已经听过”比“你肯定听说过”贴原文 |
| yt-en 4 | Empathy at the beginning for me is something that I think is really what is the heartbeat of the project when you move forward. | 对我来说，前期的同理心确实是项目推进时的核心动力。 | 以同理心为起点，在我看来，这正是推进项目时真正的核心动力。 | 平：语气或用词差别 |
| yt-en 5 | And a lot of times, when you move forward into the iteration and prototyping and some of the design phases that you go through, you need to actually refocus back and see what the empathy was that actually got you | 而且很多时候，当你推进到迭代、原型制作以及所经历的一些设计阶段时，实际上需要重新聚焦，去审视当初究竟是通过怎样的同理心推动你前进的。 | 很多时候，当你推进迭代、原型设计以及所经历的一些设计阶段时，实际上需要重新聚焦，去审视究竟是什么共情力量推动了你前行的。 | 差：“同理心”换成“共情力量”，与前句不一致 |
| yt-en 6 | started at the beginning. | 始于最初阶段。 | 始于最初。 | 平：语气或用词差别 |
| yt-en 8 | A quick story with you guys. | 跟你们讲个小故事。 | 和大家简单讲个故事。 | 平：语气或用词差别 |
| yt-en 9 | And this is a little tough story to tell, but I'm going to give it a shot. | 这是一个有点难讲的故事，不过我还是会试着说说。 | 而且这是一个有点难讲的故事，但我还是打算试着说说。 | 平：语气或用词差别 |
| yt-en 10 | Um, so, I had just finished, um, designing a big MR scanner. | 嗯，我刚完成了一个大型MR扫描仪的设计。 | 嗯，我刚刚完成了一个大型MR扫描仪的设计。 | 平：语气或用词差别 |
| yt-en 11 | How many people here have an MR scan? | 这里有多少人做过核磁共振扫描？ | 这里有多少人做过磁共振扫描？ | 平：语气或用词差别 |
| yt-ja 1 | Thank you so much. | 非常感谢。 | 太感谢了。 | 平：语气或用词差别 |
| yt-ja 2 | For your time today, | 今天的宝贵时间， | 今天感谢您的抽出时间！ | 差：“感谢您的抽出时间”不通 |
| yt-ja 4 | of all, where? | 首先，在哪里？ | 总之，在哪里？ | 差：“总之”意思错 |
| yt-ja 5 | Are you from? | 你来自哪里？ | 首先，你来自哪里？ | 差：把上一句的“首先”带进来 |
| yt-ja 9 | So, you live in Tap? | 那么，你住在塔普吗？ | 那么，你住在Tap吗？ | 平：语气或用词差别 |
| yt-ja 10 | Yes, I live in T right now. | 是的，我现在就住在塔普。 | 是的，我现在就住在Tap。 | 平：语气或用词差别 |
| yt-ja 11 | Oh, how long you live in T? | 哦，你在T住了多久啦？ | 哦，你在东京住多久啦？ | 好：“T”补成“东京”，可能对，但属于猜测 |
| yt-ja 12 | It's been two years now. | 现在已经两年了。 | 到现在已经两年了。 | 平：语气或用词差别 |
| yt-ja 14 | Two years you speak Japanese though? | 两年了，你居然还会说日语？ | 两年了，你居然还能说日语啊？ | 平：语气或用词差别 |
| yt-ja 15 | Yes, I think I can say I can speak Japanese. | 是的，我想可以说我会说日语。 | 是的，我觉得可以说我会说日语了。 | 平：语气或用词差别 |
| yt-ja 17 | Oh, yes, nice to meet you. | 哦，是的，很高兴见到你。 | 哦，没错，很高兴见到你！ | 平：语气或用词差别 |
| yt-ja 20 | Emily, you're really good at Japanese. | 艾米丽，你日语真的很好。 | 艾米丽，你日语真的很好呢！ | 平：语气或用词差别 |
| yt-ja 22 | I'm still studying. | 我还在学习。 | 我还在学习呢。 | 平：语气或用词差别 |
| yt-ja 24 | Um, this year is my ninth year, right? | 嗯，今年是我第九年，对吧？ | 嗯，今年是我第九年了吧？ | 平：语气或用词差别 |
| yt-ja 27 | So, have you been studying since you were a student? | 那么，你从学生时代起就一直在学习吗？ | 那么，你从学生时代开始就一直在学习吗？ | 平：语气或用词差别 |
| yt-ja 28 | That's right, the first time was when I was in high school, right? | 没错，第一次就是我上高中的时候，对吧？ | 没错，第一次是在我上高中的时候，对吧？ | 平：语气或用词差别 |
| yt-ja 29 | Yeah. | 对，一直都在学习呢。 | 是啊。 | 好：原文只有 Yeah，A 凭空补了半句 |
| yt-ko 1 | なるほどね。 | 原来如此啊。 | 原来是这样啊。 | 平：语气或用词差别 |
| yt-ko 2 | 이십 이십일 주년이네 올해가 우리 만났죠. | 二十二十一周年了，今年就是我们相遇的年份。 | 二十二十一周周年啦，今年就是我们相遇的年份呢。 | 平：语气或用词差别 |
| yt-ko 3 | 그 코펜하겐 덴마크에서 덴마크에서 우리가 유럽에서 만났어요. | 在丹麦的哥本哈根，我们在欧洲相遇了。 | 我们在哥本哈根，在丹麦，在丹麦，我们在欧洲相遇了。 | 差：“在丹麦，在丹麦”重复（单句重试） |
| yt-ko 4 | 왜 덴마크에 갔지 우리가? | 为什么是去丹麦的，是我们呢？ | 为何是去丹麦的我们？ | 差：问句不通 |
| yt-ko 5 | 아 영화제로 그 살인해초였지. | 啊，原来那就是电影节嘛，就是那个杀人草啊。 | 啊，那可就是电影节啊，那个杀人海草呢。 | 平：语气或用词差别 |
| yt-ko 8 | 네, 그때 2004년도니까. | 好的，那是2004年。 | 好的，那是2004年的时候。 | 平：语气或用词差别 |
| yt-ko 9 | 네. | 是的。 | 好的。 | 平：语气或用词差别 |
| yt-ko 10 | 그때 처음으로 그 보펜하겐에서 살인의 추억을. | 当时，我第一次在那博彭哈根留下了谋杀的回忆。 | 当时，首次在波本哈根拍摄了《杀人的回忆》。 | 平：B 译出片名《杀人的回忆》，但添了“拍摄”这一错误事实 |
| yt-ko 11 | 그 거기서 보고 증여를 받았는 것이 시작이었다. | 在那儿，我第一次在波本哈根感受到了《杀人的回忆》。 | 就是从那里接收了见证与赠予，这才算是开端。 | 好：A 照背景编出《杀人的回忆》，B 贴原文（B 走了单句重试） |
| yt-ko 12 | 나는 가기 전에 이상일 감독의 작품에 대해서 좀 어느 정도 알고 있었고 그. | 在去之前，我对李相一导演的作品多少还是有所了解，而且那个…… | 我在去之前，对李相一导演的作品多少还是有所了解，而且那个…… | 平：语气或用词差别 |
| yt-ko 13 | 그때 거기 영화제 우리 아시아 감독이 우리 둘밖에 없었죠. | 当时在那场电影节上，我们亚洲导演只有我们两个人呢。 | 当时在那届电影节上，我们亚洲导演只有我们两个人呢。 | 平：语气或用词差别 |
