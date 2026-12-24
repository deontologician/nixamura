; ModuleID = 'src/hold.c'
source_filename = "src/hold.c"
target datalayout = "e-m:e-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128"
target triple = "x86_64-unknown-linux-musl"

%struct.anon = type { %struct.chunk, [16384 x i8] }
%struct.chunk = type { ptr, i64, i64 }
%struct.maps = type { ptr, i64, [255 x [2 x i64]] }

@vmode = internal unnamed_addr global i1 false, align 4
@view = internal global i8 0, align 1
@held = internal global i32 0, align 4
@vmask = internal global i64 0, align 8
@log_at = internal unnamed_addr global ptr null, align 8
@.str = private unnamed_addr constant [77 x i8] c"mix: no memory to note what a child that shares its parent's memory changes\0A\00", align 1
@redo = internal unnamed_addr global i1 false, align 1
@reset = internal unnamed_addr global ptr null, align 8
@.str.1 = private unnamed_addr constant [96 x i8] c"mix: a program entered in its parent's memory asked for what holds for the whole address space\0A\00", align 1
@dumpable = internal unnamed_addr global i64 -1, align 8
@thp = internal unnamed_addr global i64 -1, align 8
@ksm = internal unnamed_addr global i64 -1, align 8
@brk_moved = internal unnamed_addr global i1 false, align 8
@armed = internal unnamed_addr global i1 false, align 1
@first = internal global %struct.anon zeroinitializer, align 8
@maps0 = internal global %struct.maps zeroinitializer, align 8
@maps_at = internal unnamed_addr global ptr null, align 8
@room_left = internal unnamed_addr global i64 0, align 8
@brk_before = internal unnamed_addr global i64 0, align 8
@room = internal unnamed_addr global ptr null, align 8
@.str.2 = private unnamed_addr constant [74 x i8] c"mix: no memory to note what a child that shares its parent's memory maps\0A\00", align 1

; Function Attrs: nounwind
define dso_local void @mix.hold.begin() local_unnamed_addr #0 {
  %1 = alloca i64, align 8
  %2 = alloca i64, align 8
  call void @llvm.lifetime.start.p0(i64 8, ptr nonnull %1) #5
  store i64 65536, ptr %1, align 8, !tbaa !2
  call void @llvm.lifetime.start.p0(i64 8, ptr nonnull %2) #5
  store i64 0, ptr %2, align 8, !tbaa !2
  %3 = load i32, ptr @held, align 4, !tbaa !6
  %4 = icmp eq i32 %3, 0
  br i1 %4, label %16, label %5

5:                                                ; preds = %0
  %6 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 39, i64 0, i64 0, i64 0, i64 0) #5, !srcloc !8
  %7 = trunc i64 %6 to i32
  %8 = icmp eq i32 %3, %7
  br i1 %8, label %13, label %9

9:                                                ; preds = %5
  %10 = load i1, ptr @vmode, align 4
  br i1 %10, label %11, label %12

11:                                               ; preds = %9
  tail call void @mix.v.log(ptr noundef nonnull @held, i64 noundef 4) #6
  br label %12

12:                                               ; preds = %11, %9
  store i32 0, ptr @held, align 4, !tbaa !6
  br label %16

13:                                               ; preds = %5
  %14 = load i32, ptr @held, align 4, !tbaa !6
  %15 = icmp eq i32 %14, 0
  br i1 %15, label %16, label %33

16:                                               ; preds = %0, %12, %13
  %17 = ptrtoint ptr %1 to i64
  %18 = ptrtoint ptr %2 to i64
  %19 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 14, i64 0, i64 %17, i64 %18, i64 8) #5, !srcloc !8
  %20 = icmp eq i64 %19, 0
  br i1 %20, label %21, label %33

21:                                               ; preds = %16
  %22 = load i1, ptr @vmode, align 4
  br i1 %22, label %23, label %26

23:                                               ; preds = %21
  call void @mix.v.log(ptr noundef nonnull @view, i64 noundef 1) #6
  %24 = load i1, ptr @vmode, align 4
  br i1 %24, label %25, label %26

25:                                               ; preds = %23
  call void @mix.v.log(ptr noundef nonnull @held, i64 noundef 4) #6
  br label %26

26:                                               ; preds = %21, %25, %23
  %27 = load i64, ptr %2, align 8, !tbaa !2
  %28 = lshr i64 %27, 16
  %29 = trunc i64 %28 to i8
  %30 = and i8 %29, 1
  store i8 %30, ptr @view, align 1, !tbaa !9
  %31 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 39, i64 0, i64 0, i64 0, i64 0) #5, !srcloc !8
  %32 = trunc i64 %31 to i32
  store i32 %32, ptr @held, align 4, !tbaa !6
  br label %33

33:                                               ; preds = %16, %13, %26
  call void @llvm.lifetime.end.p0(i64 8, ptr nonnull %2) #5
  call void @llvm.lifetime.end.p0(i64 8, ptr nonnull %1) #5
  ret void
}

; Function Attrs: mustprogress nocallback nofree nosync nounwind willreturn memory(argmem: readwrite)
declare void @llvm.lifetime.start.p0(i64 immarg, ptr captures(none)) #1

; Function Attrs: nounwind
define dso_local void @mix.v.log(ptr noundef %0, i64 noundef %1) local_unnamed_addr #0 {
  %3 = ptrtoint ptr %0 to i64
  %4 = load i1, ptr @vmode, align 4
  %5 = icmp ne i64 %1, 0
  %6 = and i1 %5, %4
  %7 = icmp ne ptr %0, null
  %8 = and i1 %7, %6
  br i1 %8, label %9, label %125

9:                                                ; preds = %2
  %10 = add i64 %1, 7
  %11 = and i64 %10, -8
  %12 = add i64 %11, 16
  %13 = load ptr, ptr @log_at, align 8, !tbaa !10
  %14 = getelementptr inbounds nuw i8, ptr %13, i64 16
  %15 = load i64, ptr %14, align 8, !tbaa !13
  %16 = add i64 %15, %12
  %17 = getelementptr inbounds nuw i8, ptr %13, i64 8
  %18 = load i64, ptr %17, align 8, !tbaa !15
  %19 = icmp ugt i64 %16, %18
  br i1 %19, label %20, label %40

20:                                               ; preds = %9
  %21 = add i64 %11, -65497
  %22 = icmp ult i64 %21, -65537
  %23 = add i64 %11, 4135
  %24 = and i64 %23, -4096
  %25 = select i1 %22, i64 %24, i64 65536
  %26 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},{r8},{r9},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 9, i64 0, i64 %25, i64 3, i64 34, i64 -1, i64 0) #5, !srcloc !16
  %27 = icmp ugt i64 %26, -4096
  br i1 %27, label %28, label %34

28:                                               ; preds = %20
  %29 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 1, i64 2, i64 ptrtoint (ptr @.str to i64), i64 76, i64 0) #5, !srcloc !8
  %30 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 39, i64 0, i64 0, i64 0, i64 0) #5, !srcloc !8
  %31 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 62, i64 %30, i64 9, i64 0, i64 0) #5, !srcloc !8
  br label %32

32:                                               ; preds = %32, %28
  %33 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 231, i64 127, i64 0, i64 0, i64 0) #5, !srcloc !8
  br label %32

34:                                               ; preds = %20
  %35 = inttoptr i64 %26 to ptr
  %36 = load ptr, ptr @log_at, align 8, !tbaa !10
  store ptr %36, ptr %35, align 8, !tbaa !17
  %37 = add i64 %25, -24
  %38 = getelementptr inbounds nuw i8, ptr %35, i64 8
  store i64 %37, ptr %38, align 8, !tbaa !15
  %39 = getelementptr inbounds nuw i8, ptr %35, i64 16
  store i64 0, ptr %39, align 8, !tbaa !13
  store ptr %35, ptr @log_at, align 8, !tbaa !10
  br label %40

40:                                               ; preds = %34, %9
  %41 = phi i64 [ 0, %34 ], [ %15, %9 ]
  %42 = phi ptr [ %35, %34 ], [ %13, %9 ]
  %43 = getelementptr inbounds nuw i8, ptr %42, i64 24
  %44 = getelementptr inbounds nuw i8, ptr %42, i64 16
  %45 = getelementptr inbounds nuw i8, ptr %43, i64 %41
  %46 = icmp ult i64 %1, 4
  br i1 %46, label %47, label %64

47:                                               ; preds = %86, %99, %64, %40
  %48 = phi i64 [ 0, %40 ], [ 0, %64 ], [ %73, %86 ], [ %91, %99 ]
  %49 = and i64 %1, 3
  %50 = icmp eq i64 %49, 0
  br i1 %50, label %60, label %51

51:                                               ; preds = %47, %51
  %52 = phi i64 [ %57, %51 ], [ %48, %47 ]
  %53 = phi i64 [ %58, %51 ], [ 0, %47 ]
  %54 = getelementptr inbounds nuw i8, ptr %0, i64 %52
  %55 = load i8, ptr %54, align 1, !tbaa !9
  %56 = getelementptr inbounds nuw i8, ptr %45, i64 %52
  store i8 %55, ptr %56, align 1, !tbaa !9
  %57 = add nuw i64 %52, 1
  %58 = add i64 %53, 1
  %59 = icmp eq i64 %58, %49
  br i1 %59, label %60, label %51, !llvm.loop !18

60:                                               ; preds = %51, %47
  %61 = phi i64 [ %48, %47 ], [ %57, %51 ]
  %62 = sub i64 %48, %1
  %63 = icmp ugt i64 %62, -4
  br i1 %63, label %101, label %106

64:                                               ; preds = %40
  %65 = ptrtoint ptr %42 to i64
  %66 = add i64 %41, %65
  %67 = add i64 %66, 24
  %68 = sub i64 %67, %3
  %69 = icmp ult i64 %68, 32
  br i1 %69, label %47, label %70

70:                                               ; preds = %64
  %71 = icmp ult i64 %1, 32
  br i1 %71, label %89, label %72

72:                                               ; preds = %70
  %73 = and i64 %1, -32
  br label %74

74:                                               ; preds = %74, %72
  %75 = phi i64 [ 0, %72 ], [ %82, %74 ]
  %76 = getelementptr inbounds nuw i8, ptr %0, i64 %75
  %77 = getelementptr inbounds nuw i8, ptr %76, i64 16
  %78 = load <16 x i8>, ptr %76, align 1, !tbaa !9
  %79 = load <16 x i8>, ptr %77, align 1, !tbaa !9
  %80 = getelementptr inbounds nuw i8, ptr %45, i64 %75
  %81 = getelementptr inbounds nuw i8, ptr %80, i64 16
  store <16 x i8> %78, ptr %80, align 1, !tbaa !9
  store <16 x i8> %79, ptr %81, align 1, !tbaa !9
  %82 = add nuw i64 %75, 32
  %83 = icmp eq i64 %82, %73
  br i1 %83, label %84, label %74, !llvm.loop !20

84:                                               ; preds = %74
  %85 = icmp eq i64 %1, %73
  br i1 %85, label %101, label %86

86:                                               ; preds = %84
  %87 = and i64 %1, 28
  %88 = icmp eq i64 %87, 0
  br i1 %88, label %47, label %89

89:                                               ; preds = %86, %70
  %90 = phi i64 [ %73, %86 ], [ 0, %70 ]
  %91 = and i64 %1, -4
  br label %92

92:                                               ; preds = %92, %89
  %93 = phi i64 [ %90, %89 ], [ %97, %92 ]
  %94 = getelementptr inbounds nuw i8, ptr %0, i64 %93
  %95 = load <4 x i8>, ptr %94, align 1, !tbaa !9
  %96 = getelementptr inbounds nuw i8, ptr %45, i64 %93
  store <4 x i8> %95, ptr %96, align 1, !tbaa !9
  %97 = add nuw i64 %93, 4
  %98 = icmp eq i64 %97, %91
  br i1 %98, label %99, label %92, !llvm.loop !24

99:                                               ; preds = %92
  %100 = icmp eq i64 %1, %91
  br i1 %100, label %101, label %47

101:                                              ; preds = %60, %106, %99, %84
  %102 = ptrtoint ptr %0 to i64
  %103 = getelementptr inbounds nuw i8, ptr %45, i64 %11
  store i64 %102, ptr %103, align 8, !tbaa !2
  %104 = getelementptr inbounds nuw i8, ptr %103, i64 8
  store i64 %1, ptr %104, align 8, !tbaa !2
  %105 = add i64 %41, %12
  store i64 %105, ptr %44, align 8, !tbaa !13
  br label %125

106:                                              ; preds = %60, %106
  %107 = phi i64 [ %123, %106 ], [ %61, %60 ]
  %108 = getelementptr inbounds nuw i8, ptr %0, i64 %107
  %109 = load i8, ptr %108, align 1, !tbaa !9
  %110 = getelementptr inbounds nuw i8, ptr %45, i64 %107
  store i8 %109, ptr %110, align 1, !tbaa !9
  %111 = add nuw i64 %107, 1
  %112 = getelementptr inbounds nuw i8, ptr %0, i64 %111
  %113 = load i8, ptr %112, align 1, !tbaa !9
  %114 = getelementptr inbounds nuw i8, ptr %45, i64 %111
  store i8 %113, ptr %114, align 1, !tbaa !9
  %115 = add nuw i64 %107, 2
  %116 = getelementptr inbounds nuw i8, ptr %0, i64 %115
  %117 = load i8, ptr %116, align 1, !tbaa !9
  %118 = getelementptr inbounds nuw i8, ptr %45, i64 %115
  store i8 %117, ptr %118, align 1, !tbaa !9
  %119 = add nuw i64 %107, 3
  %120 = getelementptr inbounds nuw i8, ptr %0, i64 %119
  %121 = load i8, ptr %120, align 1, !tbaa !9
  %122 = getelementptr inbounds nuw i8, ptr %45, i64 %119
  store i8 %121, ptr %122, align 1, !tbaa !9
  %123 = add nuw i64 %107, 4
  %124 = icmp eq i64 %123, %1
  br i1 %124, label %101, label %106, !llvm.loop !25

125:                                              ; preds = %2, %101
  ret void
}

; Function Attrs: mustprogress nocallback nofree nosync nounwind willreturn memory(argmem: readwrite)
declare void @llvm.lifetime.end.p0(i64 immarg, ptr captures(none)) #1

; Function Attrs: nounwind
define dso_local void @mix.hold.end() local_unnamed_addr #0 {
  %1 = alloca i64, align 8
  call void @llvm.lifetime.start.p0(i64 8, ptr nonnull %1) #5
  store i64 65536, ptr %1, align 8, !tbaa !2
  %2 = load i32, ptr @held, align 4, !tbaa !6
  %3 = icmp eq i32 %2, 0
  br i1 %3, label %24, label %4

4:                                                ; preds = %0
  %5 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 39, i64 0, i64 0, i64 0, i64 0) #5, !srcloc !8
  %6 = trunc i64 %5 to i32
  %7 = icmp eq i32 %2, %6
  br i1 %7, label %12, label %8

8:                                                ; preds = %4
  %9 = load i1, ptr @vmode, align 4
  br i1 %9, label %10, label %11

10:                                               ; preds = %8
  tail call void @mix.v.log(ptr noundef nonnull @held, i64 noundef 4) #6
  br label %11

11:                                               ; preds = %10, %8
  store i32 0, ptr @held, align 4, !tbaa !6
  br label %24

12:                                               ; preds = %4
  %13 = load i32, ptr @held, align 4, !tbaa !6
  %14 = icmp eq i32 %13, 0
  br i1 %14, label %24, label %15

15:                                               ; preds = %12
  %16 = load i1, ptr @vmode, align 4
  br i1 %16, label %17, label %18

17:                                               ; preds = %15
  tail call void @mix.v.log(ptr noundef nonnull @held, i64 noundef 4) #6
  br label %18

18:                                               ; preds = %17, %15
  store i32 0, ptr @held, align 4, !tbaa !6
  %19 = load i8, ptr @view, align 1, !tbaa !9
  %20 = icmp eq i8 %19, 0
  br i1 %20, label %21, label %24

21:                                               ; preds = %18
  %22 = ptrtoint ptr %1 to i64
  %23 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 14, i64 1, i64 %22, i64 0, i64 8) #5, !srcloc !8
  br label %24

24:                                               ; preds = %0, %11, %18, %21, %12
  call void @llvm.lifetime.end.p0(i64 8, ptr nonnull %1) #5
  ret void
}

; Function Attrs: nounwind
define dso_local i64 @mix.hold.sigprocmask(i64 noundef %0, ptr noundef %1, ptr noundef %2, i64 noundef %3) local_unnamed_addr #0 {
  %5 = alloca i64, align 8
  call void @llvm.lifetime.start.p0(i64 8, ptr nonnull %5) #5
  %6 = load i1, ptr @vmode, align 4
  %7 = icmp eq i64 %3, 8
  %8 = and i1 %7, %6
  %9 = icmp ult i64 %0, 3
  %10 = and i1 %9, %8
  br i1 %10, label %11, label %26

11:                                               ; preds = %4
  %12 = load i64, ptr @vmask, align 8, !tbaa !2
  %13 = icmp eq ptr %1, null
  br i1 %13, label %23, label %14

14:                                               ; preds = %11
  %15 = load i64, ptr %1, align 8, !tbaa !2
  switch i64 %0, label %21 [
    i64 0, label %16
    i64 1, label %18
  ]

16:                                               ; preds = %14
  %17 = or i64 %15, %12
  br label %21

18:                                               ; preds = %14
  %19 = xor i64 %15, -1
  %20 = and i64 %12, %19
  br label %21

21:                                               ; preds = %14, %18, %16
  %22 = phi i64 [ %17, %16 ], [ %20, %18 ], [ %15, %14 ]
  store i64 %22, ptr @vmask, align 8, !tbaa !2
  br label %23

23:                                               ; preds = %21, %11
  %24 = icmp eq ptr %2, null
  br i1 %24, label %96, label %25

25:                                               ; preds = %23
  tail call void @mix.v.log(ptr noundef nonnull %2, i64 noundef 8) #6
  store i64 %12, ptr %2, align 8, !tbaa !2
  br label %96

26:                                               ; preds = %4
  %27 = load i32, ptr @held, align 4, !tbaa !6
  %28 = icmp eq i32 %27, 0
  br i1 %28, label %44, label %29

29:                                               ; preds = %26
  %30 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 39, i64 0, i64 0, i64 0, i64 0) #5, !srcloc !8
  %31 = trunc i64 %30 to i32
  %32 = icmp eq i32 %27, %31
  br i1 %32, label %37, label %33

33:                                               ; preds = %29
  %34 = load i1, ptr @vmode, align 4
  br i1 %34, label %35, label %36

35:                                               ; preds = %33
  tail call void @mix.v.log(ptr noundef nonnull @held, i64 noundef 4) #6
  br label %36

36:                                               ; preds = %35, %33
  store i32 0, ptr @held, align 4, !tbaa !6
  br label %44

37:                                               ; preds = %29
  %38 = load i32, ptr @held, align 4, !tbaa !6
  %39 = icmp eq i32 %38, 0
  %40 = icmp ne i64 %3, 8
  %41 = or i1 %40, %39
  %42 = icmp ugt i64 %0, 2
  %43 = or i1 %42, %41
  br i1 %43, label %44, label %48

44:                                               ; preds = %26, %36, %37
  %45 = ptrtoint ptr %1 to i64
  %46 = ptrtoint ptr %2 to i64
  %47 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 14, i64 %0, i64 %45, i64 %46, i64 %3) #5, !srcloc !8
  br label %96

48:                                               ; preds = %37
  %49 = icmp eq ptr %1, null
  br i1 %49, label %50, label %53

50:                                               ; preds = %48
  %51 = ptrtoint ptr %2 to i64
  %52 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 14, i64 %0, i64 0, i64 %51, i64 8) #5, !srcloc !8
  br label %65

53:                                               ; preds = %48
  %54 = load i64, ptr %1, align 8, !tbaa !2
  store i64 %54, ptr %5, align 8, !tbaa !2
  switch i64 %0, label %61 [
    i64 1, label %55
    i64 2, label %57
  ]

55:                                               ; preds = %53
  %56 = and i64 %54, -65537
  br label %59

57:                                               ; preds = %53
  %58 = or i64 %54, 65536
  br label %59

59:                                               ; preds = %55, %57
  %60 = phi i64 [ %58, %57 ], [ %56, %55 ]
  store i64 %60, ptr %5, align 8, !tbaa !2
  br label %61

61:                                               ; preds = %59, %53
  %62 = ptrtoint ptr %5 to i64
  %63 = ptrtoint ptr %2 to i64
  %64 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 14, i64 %0, i64 %62, i64 %63, i64 8) #5, !srcloc !8
  br label %65

65:                                               ; preds = %61, %50
  %66 = phi i64 [ %64, %61 ], [ %52, %50 ]
  %67 = icmp eq i64 %66, 0
  br i1 %67, label %68, label %96

68:                                               ; preds = %65
  %69 = load i8, ptr @view, align 1, !tbaa !9
  %70 = load i1, ptr @vmode, align 4
  br i1 %70, label %71, label %72

71:                                               ; preds = %68
  call void @mix.v.log(ptr noundef nonnull @view, i64 noundef 1) #6
  br label %72

72:                                               ; preds = %71, %68
  br i1 %49, label %88, label %73

73:                                               ; preds = %72
  %74 = load i64, ptr %1, align 8, !tbaa !2
  switch i64 %0, label %85 [
    i64 0, label %75
    i64 1, label %78
    i64 2, label %81
  ]

75:                                               ; preds = %73
  %76 = and i64 %74, 65536
  %77 = icmp eq i64 %76, 0
  br i1 %77, label %88, label %86

78:                                               ; preds = %73
  %79 = and i64 %74, 65536
  %80 = icmp eq i64 %79, 0
  br i1 %80, label %88, label %86

81:                                               ; preds = %73
  %82 = lshr i64 %74, 16
  %83 = trunc i64 %82 to i8
  %84 = and i8 %83, 1
  br label %86

85:                                               ; preds = %73
  unreachable

86:                                               ; preds = %78, %75, %81
  %87 = phi i8 [ %84, %81 ], [ 1, %75 ], [ 0, %78 ]
  store i8 %87, ptr @view, align 1, !tbaa !9
  br label %88

88:                                               ; preds = %86, %78, %75, %72
  %89 = icmp eq ptr %2, null
  br i1 %89, label %96, label %90

90:                                               ; preds = %88
  %91 = icmp eq i8 %69, 0
  %92 = load i64, ptr %2, align 8, !tbaa !2
  %93 = and i64 %92, -65537
  %94 = select i1 %91, i64 0, i64 65536
  %95 = or disjoint i64 %93, %94
  store i64 %95, ptr %2, align 8, !tbaa !2
  br label %96

96:                                               ; preds = %88, %90, %65, %23, %25, %44
  %97 = phi i64 [ %47, %44 ], [ 0, %25 ], [ 0, %23 ], [ %66, %65 ], [ 0, %90 ], [ 0, %88 ]
  call void @llvm.lifetime.end.p0(i64 8, ptr nonnull %5) #5
  ret i64 %97
}

; Function Attrs: noreturn nounwind
define internal fastcc void @die(ptr noundef %0, i64 noundef range(i64 73, 96) %1) unnamed_addr #2 {
  %3 = ptrtoint ptr %0 to i64
  %4 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 1, i64 2, i64 %3, i64 %1, i64 0) #5, !srcloc !8
  %5 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 39, i64 0, i64 0, i64 0, i64 0) #5, !srcloc !8
  %6 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 62, i64 %5, i64 9, i64 0, i64 0) #5, !srcloc !8
  br label %7

7:                                                ; preds = %7, %2
  %8 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 231, i64 127, i64 0, i64 0, i64 0) #5, !srcloc !8
  br label %7
}

; Function Attrs: nounwind
define dso_local ptr @mix.v.malloc(ptr noundef readonly captures(none) %0, i64 noundef %1) local_unnamed_addr #0 {
  %3 = load i1, ptr @vmode, align 4
  br i1 %3, label %4, label %7

4:                                                ; preds = %2
  %5 = tail call i64 @llvm.umax.i64(i64 %1, i64 1)
  %6 = tail call fastcc ptr @room_for(i64 noundef %5) #6
  br label %9

7:                                                ; preds = %2
  %8 = tail call ptr %0(i64 noundef %1) #7
  br label %9

9:                                                ; preds = %7, %4
  %10 = phi ptr [ %6, %4 ], [ %8, %7 ]
  ret ptr %10
}

; Function Attrs: nounwind
define internal fastcc ptr @room_for(i64 noundef %0) unnamed_addr #0 {
  %2 = add i64 %0, 15
  %3 = and i64 %2, -16
  %4 = load i64, ptr @room_left, align 8, !tbaa !2
  %5 = icmp ugt i64 %3, %4
  br i1 %5, label %9, label %6

6:                                                ; preds = %1
  %7 = load ptr, ptr @room, align 8, !tbaa !26
  %8 = sub nuw i64 %4, %3
  br label %48

9:                                                ; preds = %1
  %10 = icmp ugt i64 %3, 65536
  %11 = add i64 %3, 4095
  %12 = and i64 %11, -4096
  %13 = select i1 %10, i64 %12, i64 65536
  %14 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},{r8},{r9},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 9, i64 0, i64 %13, i64 3, i64 34, i64 -1, i64 0) #5, !srcloc !16
  %15 = icmp ugt i64 %14, -4096
  br i1 %15, label %52, label %16

16:                                               ; preds = %9
  %17 = load ptr, ptr @maps_at, align 8, !tbaa !28
  %18 = getelementptr inbounds nuw i8, ptr %17, i64 8
  %19 = load i64, ptr %18, align 8, !tbaa !30
  %20 = icmp eq i64 %19, 255
  br i1 %20, label %21, label %34

21:                                               ; preds = %16
  %22 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},{r8},{r9},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 9, i64 0, i64 4096, i64 3, i64 34, i64 -1, i64 0) #5, !srcloc !16
  %23 = icmp ugt i64 %22, -4096
  br i1 %23, label %24, label %30

24:                                               ; preds = %21
  %25 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 1, i64 2, i64 ptrtoint (ptr @.str.2 to i64), i64 73, i64 0) #5, !srcloc !8
  %26 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 39, i64 0, i64 0, i64 0, i64 0) #5, !srcloc !8
  %27 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 62, i64 %26, i64 9, i64 0, i64 0) #5, !srcloc !8
  br label %28

28:                                               ; preds = %28, %24
  %29 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 231, i64 127, i64 0, i64 0, i64 0) #5, !srcloc !8
  br label %28

30:                                               ; preds = %21
  %31 = inttoptr i64 %22 to ptr
  %32 = load ptr, ptr @maps_at, align 8, !tbaa !28
  store ptr %32, ptr %31, align 8, !tbaa !32
  %33 = getelementptr inbounds nuw i8, ptr %31, i64 8
  store i64 0, ptr %33, align 8, !tbaa !30
  store ptr %31, ptr @maps_at, align 8, !tbaa !28
  br label %34

34:                                               ; preds = %16, %30
  %35 = phi i64 [ 0, %30 ], [ %19, %16 ]
  %36 = phi ptr [ %31, %30 ], [ %17, %16 ]
  %37 = getelementptr inbounds nuw i8, ptr %36, i64 16
  %38 = getelementptr inbounds nuw i8, ptr %36, i64 8
  %39 = getelementptr inbounds nuw [255 x [2 x i64]], ptr %37, i64 0, i64 %35
  store i64 %14, ptr %39, align 8, !tbaa !2
  %40 = shl nuw nsw i64 %35, 4
  %41 = getelementptr inbounds nuw i8, ptr %37, i64 %40
  %42 = getelementptr inbounds nuw i8, ptr %41, i64 8
  store i64 %13, ptr %42, align 8, !tbaa !2
  %43 = add i64 %35, 1
  store i64 %43, ptr %38, align 8, !tbaa !30
  %44 = sub i64 %13, %3
  %45 = load i64, ptr @room_left, align 8, !tbaa !2
  %46 = icmp ult i64 %44, %45
  %47 = inttoptr i64 %14 to ptr
  br i1 %46, label %52, label %48

48:                                               ; preds = %34, %6
  %49 = phi i64 [ %8, %6 ], [ %44, %34 ]
  %50 = phi ptr [ %7, %6 ], [ %47, %34 ]
  %51 = getelementptr inbounds nuw i8, ptr %50, i64 %3
  store ptr %51, ptr @room, align 8, !tbaa !26
  store i64 %49, ptr @room_left, align 8, !tbaa !2
  br label %52

52:                                               ; preds = %34, %9, %48
  %53 = phi ptr [ %50, %48 ], [ null, %9 ], [ %47, %34 ]
  ret ptr %53
}

; Function Attrs: nounwind
define dso_local ptr @mix.v.calloc(ptr noundef readonly captures(none) %0, i64 noundef %1, i64 noundef %2) local_unnamed_addr #0 {
  %4 = load i1, ptr @vmode, align 4
  br i1 %4, label %7, label %5

5:                                                ; preds = %3
  %6 = tail call ptr %0(i64 noundef %1, i64 noundef %2) #7
  br label %16

7:                                                ; preds = %3
  %8 = icmp eq i64 %2, 0
  br i1 %8, label %12, label %9

9:                                                ; preds = %7
  %10 = tail call { i64, i1 } @llvm.umul.with.overflow.i64(i64 %2, i64 %1)
  %11 = extractvalue { i64, i1 } %10, 1
  br i1 %11, label %16, label %12

12:                                               ; preds = %9, %7
  %13 = mul i64 %2, %1
  %14 = tail call i64 @llvm.umax.i64(i64 %13, i64 1)
  %15 = tail call fastcc ptr @room_for(i64 noundef %14) #6
  br label %16

16:                                               ; preds = %9, %12, %5
  %17 = phi ptr [ %15, %12 ], [ %6, %5 ], [ null, %9 ]
  ret ptr %17
}

; Function Attrs: nounwind
define dso_local void @mix.v.free(ptr noundef readonly captures(none) %0, ptr noundef %1) local_unnamed_addr #0 {
  %3 = load i1, ptr @vmode, align 4
  br i1 %3, label %5, label %4

4:                                                ; preds = %2
  tail call void %0(ptr noundef %1) #7
  br label %5

5:                                                ; preds = %4, %2
  ret void
}

; Function Attrs: nounwind
define dso_local void @mix.v.escape() local_unnamed_addr #0 {
  %1 = load i1, ptr @vmode, align 4
  br i1 %1, label %3, label %2

2:                                                ; preds = %0
  ret void

3:                                                ; preds = %0
  store i1 true, ptr @redo, align 1
  br label %4

4:                                                ; preds = %4, %3
  %5 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 231, i64 0, i64 0, i64 0, i64 0) #5, !srcloc !8
  br label %4
}

; Function Attrs: nounwind
define dso_local void @mix.v.unmask() local_unnamed_addr #0 {
  %1 = alloca [4 x i64], align 16
  %2 = load i1, ptr @vmode, align 4
  br i1 %2, label %3, label %20

3:                                                ; preds = %0
  %4 = ptrtoint ptr %1 to i64
  br label %7

5:                                                ; preds = %17
  %6 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 14, i64 2, i64 ptrtoint (ptr @vmask to i64), i64 0, i64 8) #5, !srcloc !8
  br label %20

7:                                                ; preds = %3, %17
  %8 = phi i64 [ 1, %3 ], [ %18, %17 ]
  call void @llvm.lifetime.start.p0(i64 32, ptr nonnull %1) #5
  call void @llvm.memset.p0.i64(ptr noundef nonnull align 16 dereferenceable(32) %1, i8 0, i64 32, i1 false)
  switch i64 %8, label %9 [
    i64 19, label %17
    i64 9, label %17
  ]

9:                                                ; preds = %7
  %10 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 13, i64 %8, i64 0, i64 %4, i64 8) #5, !srcloc !8
  %11 = icmp ne i64 %10, 0
  %12 = load i64, ptr %1, align 16
  %13 = icmp ult i64 %12, 2
  %14 = select i1 %11, i1 true, i1 %13
  br i1 %14, label %17, label %15

15:                                               ; preds = %9
  store <4 x i64> zeroinitializer, ptr %1, align 16, !tbaa !2
  %16 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 13, i64 %8, i64 %4, i64 0, i64 8) #5, !srcloc !8
  br label %17

17:                                               ; preds = %9, %7, %7, %15
  call void @llvm.lifetime.end.p0(i64 32, ptr nonnull %1) #5
  %18 = add nuw nsw i64 %8, 1
  %19 = icmp eq i64 %18, 65
  br i1 %19, label %5, label %7, !llvm.loop !33

20:                                               ; preds = %0, %5
  ret void
}

; Function Attrs: mustprogress nocallback nofree nounwind willreturn memory(argmem: write)
declare void @llvm.memset.p0.i64(ptr writeonly captures(none), i8, i64, i1 immarg) #3

; Function Attrs: nounwind
define dso_local void @mix.v.commit(ptr noundef %0) local_unnamed_addr #0 {
  %2 = alloca [4 x i64], align 16
  %3 = load i1, ptr @vmode, align 4
  br i1 %3, label %4, label %26

4:                                                ; preds = %1
  %5 = icmp eq ptr %0, null
  br i1 %5, label %6, label %9

6:                                                ; preds = %4
  store i1 true, ptr @redo, align 1
  br label %7

7:                                                ; preds = %7, %6
  %8 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 231, i64 0, i64 0, i64 0, i64 0) #5, !srcloc !8
  br label %7

9:                                                ; preds = %4
  store ptr %0, ptr @reset, align 8, !tbaa !34
  %10 = ptrtoint ptr %2 to i64
  br label %11

11:                                               ; preds = %21, %9
  %12 = phi i64 [ 1, %9 ], [ %22, %21 ]
  call void @llvm.lifetime.start.p0(i64 32, ptr nonnull %2) #5
  call void @llvm.memset.p0.i64(ptr noundef nonnull align 16 dereferenceable(32) %2, i8 0, i64 32, i1 false)
  switch i64 %12, label %13 [
    i64 19, label %21
    i64 9, label %21
  ]

13:                                               ; preds = %11
  %14 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 13, i64 %12, i64 0, i64 %10, i64 8) #5, !srcloc !8
  %15 = icmp ne i64 %14, 0
  %16 = load i64, ptr %2, align 16
  %17 = icmp ult i64 %16, 2
  %18 = select i1 %15, i1 true, i1 %17
  br i1 %18, label %21, label %19

19:                                               ; preds = %13
  store <4 x i64> zeroinitializer, ptr %2, align 16, !tbaa !2
  %20 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 13, i64 %12, i64 %10, i64 0, i64 8) #5, !srcloc !8
  br label %21

21:                                               ; preds = %19, %13, %11, %11
  call void @llvm.lifetime.end.p0(i64 32, ptr nonnull %2) #5
  %22 = add nuw nsw i64 %12, 1
  %23 = icmp eq i64 %22, 65
  br i1 %23, label %24, label %11, !llvm.loop !33

24:                                               ; preds = %21
  %25 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 14, i64 2, i64 ptrtoint (ptr @vmask to i64), i64 0, i64 8) #5, !srcloc !8
  br label %26

26:                                               ; preds = %1, %24
  ret void
}

; Function Attrs: nounwind
define dso_local i64 @mix.v.sys(i64 noundef %0, i64 noundef %1, i64 noundef %2, i64 noundef %3, i64 noundef %4, i64 noundef %5, i64 noundef %6) local_unnamed_addr #0 {
  %8 = load i1, ptr @vmode, align 4
  br i1 %8, label %11, label %9

9:                                                ; preds = %7
  %10 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},{r8},{r9},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 %0, i64 %1, i64 %2, i64 %3, i64 %4, i64 %5, i64 %6) #5, !srcloc !16
  br label %84

11:                                               ; preds = %7
  switch i64 %0, label %48 [
    i64 30, label %12
    i64 151, label %12
    i64 152, label %12
    i64 154, label %12
    i64 206, label %12
    i64 323, label %12
    i64 324, label %12
    i64 157, label %22
    i64 12, label %45
  ]

12:                                               ; preds = %11, %11, %11, %11, %11, %11, %11
  %13 = icmp ne i64 %0, 324
  %14 = icmp ne i64 %1, 0
  %15 = or i1 %13, %14
  br i1 %15, label %16, label %48

16:                                               ; preds = %12
  %17 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 1, i64 2, i64 ptrtoint (ptr @.str.1 to i64), i64 95, i64 0) #5, !srcloc !8
  %18 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 39, i64 0, i64 0, i64 0, i64 0) #5, !srcloc !8
  %19 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 62, i64 %18, i64 9, i64 0, i64 0) #5, !srcloc !8
  br label %20

20:                                               ; preds = %20, %16
  %21 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 231, i64 127, i64 0, i64 0, i64 0) #5, !srcloc !8
  br label %20

22:                                               ; preds = %11
  switch i64 %1, label %24 [
    i64 35, label %84
    i64 65, label %23
  ]

23:                                               ; preds = %22
  tail call fastcc void @die(ptr noundef nonnull @.str.1, i64 noundef 95) #6
  unreachable

24:                                               ; preds = %22
  %25 = icmp eq i64 %1, 4
  %26 = load i64, ptr @dumpable, align 8
  %27 = icmp slt i64 %26, 0
  %28 = select i1 %25, i1 %27, i1 false
  br i1 %28, label %29, label %31

29:                                               ; preds = %24
  %30 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 157, i64 3, i64 0, i64 0, i64 0) #5, !srcloc !8
  store i64 %30, ptr @dumpable, align 8, !tbaa !2
  br label %48

31:                                               ; preds = %24
  %32 = icmp eq i64 %1, 41
  %33 = load i64, ptr @thp, align 8
  %34 = icmp slt i64 %33, 0
  %35 = select i1 %32, i1 %34, i1 false
  br i1 %35, label %36, label %38

36:                                               ; preds = %31
  %37 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 157, i64 42, i64 0, i64 0, i64 0) #5, !srcloc !8
  store i64 %37, ptr @thp, align 8, !tbaa !2
  br label %48

38:                                               ; preds = %31
  %39 = icmp eq i64 %1, 67
  %40 = load i64, ptr @ksm, align 8
  %41 = icmp slt i64 %40, 0
  %42 = select i1 %39, i1 %41, i1 false
  br i1 %42, label %43, label %48

43:                                               ; preds = %38
  %44 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 157, i64 68, i64 0, i64 0, i64 0) #5, !srcloc !8
  store i64 %44, ptr @ksm, align 8, !tbaa !2
  br label %48

45:                                               ; preds = %11
  %46 = icmp eq i64 %1, 0
  br i1 %46, label %48, label %47

47:                                               ; preds = %45
  store i1 true, ptr @brk_moved, align 8
  br label %48

48:                                               ; preds = %29, %36, %45, %47, %38, %43, %12, %11
  %49 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},{r8},{r9},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 %0, i64 %1, i64 %2, i64 %3, i64 %4, i64 %5, i64 %6) #5, !srcloc !16
  %50 = icmp eq i64 %0, 9
  %51 = icmp eq i64 %0, 25
  %52 = or i1 %50, %51
  %53 = icmp ult i64 %49, -4095
  %54 = select i1 %52, i1 %53, i1 false
  br i1 %54, label %55, label %84

55:                                               ; preds = %48
  %56 = select i1 %50, i64 %2, i64 %3
  %57 = load ptr, ptr @maps_at, align 8, !tbaa !28
  %58 = getelementptr inbounds nuw i8, ptr %57, i64 8
  %59 = load i64, ptr %58, align 8, !tbaa !30
  %60 = icmp eq i64 %59, 255
  br i1 %60, label %61, label %74

61:                                               ; preds = %55
  %62 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},{r8},{r9},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 9, i64 0, i64 4096, i64 3, i64 34, i64 -1, i64 0) #5, !srcloc !16
  %63 = icmp ugt i64 %62, -4096
  br i1 %63, label %64, label %70

64:                                               ; preds = %61
  %65 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 1, i64 2, i64 ptrtoint (ptr @.str.2 to i64), i64 73, i64 0) #5, !srcloc !8
  %66 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 39, i64 0, i64 0, i64 0, i64 0) #5, !srcloc !8
  %67 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 62, i64 %66, i64 9, i64 0, i64 0) #5, !srcloc !8
  br label %68

68:                                               ; preds = %68, %64
  %69 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 231, i64 127, i64 0, i64 0, i64 0) #5, !srcloc !8
  br label %68

70:                                               ; preds = %61
  %71 = inttoptr i64 %62 to ptr
  %72 = load ptr, ptr @maps_at, align 8, !tbaa !28
  store ptr %72, ptr %71, align 8, !tbaa !32
  %73 = getelementptr inbounds nuw i8, ptr %71, i64 8
  store i64 0, ptr %73, align 8, !tbaa !30
  store ptr %71, ptr @maps_at, align 8, !tbaa !28
  br label %74

74:                                               ; preds = %55, %70
  %75 = phi i64 [ 0, %70 ], [ %59, %55 ]
  %76 = phi ptr [ %71, %70 ], [ %57, %55 ]
  %77 = getelementptr inbounds nuw i8, ptr %76, i64 16
  %78 = getelementptr inbounds nuw i8, ptr %76, i64 8
  %79 = getelementptr inbounds nuw [255 x [2 x i64]], ptr %77, i64 0, i64 %75
  store i64 %49, ptr %79, align 8, !tbaa !2
  %80 = shl nuw nsw i64 %75, 4
  %81 = getelementptr inbounds nuw i8, ptr %77, i64 %80
  %82 = getelementptr inbounds nuw i8, ptr %81, i64 8
  store i64 %56, ptr %82, align 8, !tbaa !2
  %83 = add i64 %75, 1
  store i64 %83, ptr %78, align 8, !tbaa !30
  br label %84

84:                                               ; preds = %74, %48, %22, %9
  %85 = phi i64 [ %10, %9 ], [ -1, %22 ], [ %49, %48 ], [ %49, %74 ]
  ret i64 %85
}

; Function Attrs: nounwind
define dso_local range(i64 57, 59) i64 @mix.v.pre(ptr noundef readonly captures(none) %0) local_unnamed_addr #0 {
  %2 = load i1, ptr @vmode, align 4
  %3 = load i1, ptr @armed, align 1
  %4 = select i1 %2, i1 true, i1 %3
  br i1 %4, label %10, label %5

5:                                                ; preds = %1
  %6 = load i8, ptr %0, align 1, !tbaa !9
  %7 = icmp eq i8 %6, 0
  br i1 %7, label %8, label %10

8:                                                ; preds = %5
  store ptr null, ptr @first, align 8, !tbaa !35
  store i64 16384, ptr getelementptr inbounds nuw (i8, ptr @first, i64 8), align 8, !tbaa !37
  store i64 0, ptr getelementptr inbounds nuw (i8, ptr @first, i64 16), align 8, !tbaa !38
  store ptr @first, ptr @log_at, align 8, !tbaa !10
  store i1 false, ptr @redo, align 1
  store ptr null, ptr @reset, align 8, !tbaa !34
  store ptr null, ptr @maps0, align 8, !tbaa !32
  store i64 0, ptr getelementptr inbounds nuw (i8, ptr @maps0, i64 8), align 8, !tbaa !30
  store ptr @maps0, ptr @maps_at, align 8, !tbaa !28
  store i64 0, ptr @room_left, align 8, !tbaa !2
  store i1 false, ptr @brk_moved, align 8
  store i64 -1, ptr @ksm, align 8, !tbaa !2
  store i64 -1, ptr @thp, align 8, !tbaa !2
  store i64 -1, ptr @dumpable, align 8, !tbaa !2
  %9 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 12, i64 0, i64 0, i64 0, i64 0) #5, !srcloc !8
  store i64 %9, ptr @brk_before, align 8, !tbaa !2
  tail call void @mix.hold.begin() #6
  store i1 true, ptr @armed, align 1
  br label %10

10:                                               ; preds = %1, %5, %8
  %11 = phi i64 [ 58, %8 ], [ 57, %5 ], [ 57, %1 ]
  ret i64 %11
}

; Function Attrs: nounwind
define dso_local i64 @mix.v.done(ptr noundef writeonly captures(none) %0, i64 noundef %1) local_unnamed_addr #0 {
  %3 = alloca i64, align 8
  %4 = alloca i64, align 8
  %5 = alloca i64, align 8
  %6 = icmp eq i64 %1, 0
  %7 = load i1, ptr @armed, align 1
  br i1 %6, label %8, label %21

8:                                                ; preds = %2
  br i1 %7, label %9, label %206

9:                                                ; preds = %8
  call void @llvm.lifetime.start.p0(i64 8, ptr nonnull %4) #5
  store i64 -1, ptr %4, align 8, !tbaa !2
  call void @llvm.lifetime.start.p0(i64 8, ptr nonnull %5) #5
  store i64 0, ptr %5, align 8, !tbaa !2
  %10 = ptrtoint ptr %4 to i64
  %11 = ptrtoint ptr %5 to i64
  %12 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 14, i64 2, i64 %10, i64 %11, i64 8) #5, !srcloc !8
  %13 = load i32, ptr @held, align 4, !tbaa !6
  %14 = icmp eq i32 %13, 0
  %15 = load i8, ptr @view, align 1
  %16 = icmp ne i8 %15, 0
  %17 = select i1 %14, i1 true, i1 %16
  %18 = load i64, ptr %5, align 8, !tbaa !2
  %19 = and i64 %18, -65537
  %20 = select i1 %17, i64 %18, i64 %19
  store i64 %20, ptr @vmask, align 8, !tbaa !2
  store i1 true, ptr @vmode, align 4
  call void @llvm.lifetime.end.p0(i64 8, ptr nonnull %5) #5
  call void @llvm.lifetime.end.p0(i64 8, ptr nonnull %4) #5
  br label %206

21:                                               ; preds = %2
  br i1 %7, label %22, label %206

22:                                               ; preds = %21
  store i1 false, ptr @armed, align 1
  store i1 false, ptr @vmode, align 4
  %23 = load ptr, ptr @log_at, align 8, !tbaa !10
  %24 = icmp eq ptr %23, null
  br i1 %24, label %25, label %28

25:                                               ; preds = %137, %22
  store ptr @first, ptr @log_at, align 8, !tbaa !10
  %26 = load ptr, ptr @reset, align 8, !tbaa !34
  %27 = icmp eq ptr %26, null
  br i1 %27, label %140, label %139

28:                                               ; preds = %22, %137
  %29 = phi ptr [ %30, %137 ], [ %23, %22 ]
  %30 = load ptr, ptr %29, align 8, !tbaa !17
  %31 = getelementptr inbounds nuw i8, ptr %29, i64 24
  %32 = getelementptr inbounds nuw i8, ptr %29, i64 16
  %33 = load i64, ptr %32, align 8, !tbaa !13
  %34 = icmp eq i64 %33, 0
  br i1 %34, label %129, label %35

35:                                               ; preds = %28
  %36 = ptrtoint ptr %29 to i64
  br label %37

37:                                               ; preds = %35, %106
  %38 = phi i64 [ %108, %106 ], [ %33, %35 ]
  %39 = getelementptr inbounds nuw i8, ptr %31, i64 %38
  %40 = getelementptr inbounds i8, ptr %39, i64 -8
  %41 = load i64, ptr %40, align 8, !tbaa !2
  %42 = getelementptr inbounds i8, ptr %39, i64 -16
  %43 = load i64, ptr %42, align 8, !tbaa !2
  %44 = inttoptr i64 %43 to ptr
  %45 = add i64 %41, 7
  %46 = and i64 %45, -8
  %47 = sub i64 0, %46
  %48 = getelementptr inbounds i8, ptr %42, i64 %47
  %49 = icmp eq i64 %41, 0
  br i1 %49, label %106, label %50

50:                                               ; preds = %37
  %51 = icmp ult i64 %41, 4
  br i1 %51, label %52, label %69

52:                                               ; preds = %91, %104, %69, %50
  %53 = phi i64 [ 0, %50 ], [ 0, %69 ], [ %78, %91 ], [ %96, %104 ]
  %54 = and i64 %41, 3
  %55 = icmp eq i64 %54, 0
  br i1 %55, label %65, label %56

56:                                               ; preds = %52, %56
  %57 = phi i64 [ %62, %56 ], [ %53, %52 ]
  %58 = phi i64 [ %63, %56 ], [ 0, %52 ]
  %59 = getelementptr inbounds nuw i8, ptr %48, i64 %57
  %60 = load i8, ptr %59, align 1, !tbaa !9
  %61 = getelementptr inbounds nuw i8, ptr %44, i64 %57
  store i8 %60, ptr %61, align 1, !tbaa !9
  %62 = add nuw i64 %57, 1
  %63 = add i64 %58, 1
  %64 = icmp eq i64 %63, %54
  br i1 %64, label %65, label %56, !llvm.loop !39

65:                                               ; preds = %56, %52
  %66 = phi i64 [ %53, %52 ], [ %62, %56 ]
  %67 = sub i64 %53, %41
  %68 = icmp ugt i64 %67, -4
  br i1 %68, label %106, label %110

69:                                               ; preds = %50
  %70 = sub i64 %43, %36
  %71 = add i64 %70, -8
  %72 = add i64 %71, %46
  %73 = sub i64 %72, %38
  %74 = icmp ult i64 %73, 32
  br i1 %74, label %52, label %75

75:                                               ; preds = %69
  %76 = icmp ult i64 %41, 32
  br i1 %76, label %94, label %77

77:                                               ; preds = %75
  %78 = and i64 %41, -32
  br label %79

79:                                               ; preds = %79, %77
  %80 = phi i64 [ 0, %77 ], [ %87, %79 ]
  %81 = getelementptr inbounds nuw i8, ptr %48, i64 %80
  %82 = getelementptr inbounds nuw i8, ptr %81, i64 16
  %83 = load <16 x i8>, ptr %81, align 1, !tbaa !9
  %84 = load <16 x i8>, ptr %82, align 1, !tbaa !9
  %85 = getelementptr inbounds nuw i8, ptr %44, i64 %80
  %86 = getelementptr inbounds nuw i8, ptr %85, i64 16
  store <16 x i8> %83, ptr %85, align 1, !tbaa !9
  store <16 x i8> %84, ptr %86, align 1, !tbaa !9
  %87 = add nuw i64 %80, 32
  %88 = icmp eq i64 %87, %78
  br i1 %88, label %89, label %79, !llvm.loop !40

89:                                               ; preds = %79
  %90 = icmp eq i64 %41, %78
  br i1 %90, label %106, label %91

91:                                               ; preds = %89
  %92 = and i64 %41, 28
  %93 = icmp eq i64 %92, 0
  br i1 %93, label %52, label %94

94:                                               ; preds = %91, %75
  %95 = phi i64 [ %78, %91 ], [ 0, %75 ]
  %96 = and i64 %41, -4
  br label %97

97:                                               ; preds = %97, %94
  %98 = phi i64 [ %95, %94 ], [ %102, %97 ]
  %99 = getelementptr inbounds nuw i8, ptr %48, i64 %98
  %100 = load <4 x i8>, ptr %99, align 1, !tbaa !9
  %101 = getelementptr inbounds nuw i8, ptr %44, i64 %98
  store <4 x i8> %100, ptr %101, align 1, !tbaa !9
  %102 = add nuw i64 %98, 4
  %103 = icmp eq i64 %102, %96
  br i1 %103, label %104, label %97, !llvm.loop !41

104:                                              ; preds = %97
  %105 = icmp eq i64 %41, %96
  br i1 %105, label %106, label %52

106:                                              ; preds = %65, %110, %89, %104, %37
  %107 = add i64 %38, -16
  %108 = sub i64 %107, %46
  %109 = icmp eq i64 %108, 0
  br i1 %109, label %129, label %37, !llvm.loop !42

110:                                              ; preds = %65, %110
  %111 = phi i64 [ %127, %110 ], [ %66, %65 ]
  %112 = getelementptr inbounds nuw i8, ptr %48, i64 %111
  %113 = load i8, ptr %112, align 1, !tbaa !9
  %114 = getelementptr inbounds nuw i8, ptr %44, i64 %111
  store i8 %113, ptr %114, align 1, !tbaa !9
  %115 = add nuw i64 %111, 1
  %116 = getelementptr inbounds nuw i8, ptr %48, i64 %115
  %117 = load i8, ptr %116, align 1, !tbaa !9
  %118 = getelementptr inbounds nuw i8, ptr %44, i64 %115
  store i8 %117, ptr %118, align 1, !tbaa !9
  %119 = add nuw i64 %111, 2
  %120 = getelementptr inbounds nuw i8, ptr %48, i64 %119
  %121 = load i8, ptr %120, align 1, !tbaa !9
  %122 = getelementptr inbounds nuw i8, ptr %44, i64 %119
  store i8 %121, ptr %122, align 1, !tbaa !9
  %123 = add nuw i64 %111, 3
  %124 = getelementptr inbounds nuw i8, ptr %48, i64 %123
  %125 = load i8, ptr %124, align 1, !tbaa !9
  %126 = getelementptr inbounds nuw i8, ptr %44, i64 %123
  store i8 %125, ptr %126, align 1, !tbaa !9
  %127 = add nuw i64 %111, 4
  %128 = icmp eq i64 %127, %41
  br i1 %128, label %106, label %110, !llvm.loop !43

129:                                              ; preds = %106, %28
  %130 = icmp eq ptr %29, @first
  br i1 %130, label %137, label %131

131:                                              ; preds = %129
  %132 = ptrtoint ptr %29 to i64
  %133 = getelementptr inbounds nuw i8, ptr %29, i64 8
  %134 = load i64, ptr %133, align 8, !tbaa !15
  %135 = add i64 %134, 24
  %136 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 11, i64 %132, i64 %135, i64 0, i64 0) #5, !srcloc !8
  br label %137

137:                                              ; preds = %131, %129
  %138 = icmp eq ptr %30, null
  br i1 %138, label %25, label %28, !llvm.loop !44

139:                                              ; preds = %25
  tail call void %26() #7
  br label %140

140:                                              ; preds = %139, %25
  store ptr null, ptr @reset, align 8, !tbaa !34
  %141 = load ptr, ptr @maps_at, align 8, !tbaa !28
  %142 = icmp eq ptr %141, null
  br i1 %142, label %143, label %145

143:                                              ; preds = %168, %140
  store ptr @maps0, ptr @maps_at, align 8, !tbaa !28
  store i64 0, ptr getelementptr inbounds nuw (i8, ptr @maps0, i64 8), align 8, !tbaa !30
  %144 = load i1, ptr @brk_moved, align 8
  br i1 %144, label %170, label %173

145:                                              ; preds = %140, %168
  %146 = phi ptr [ %147, %168 ], [ %141, %140 ]
  %147 = load ptr, ptr %146, align 8, !tbaa !32
  %148 = getelementptr inbounds nuw i8, ptr %146, i64 8
  %149 = load i64, ptr %148, align 8, !tbaa !30
  %150 = icmp eq i64 %149, 0
  br i1 %150, label %153, label %151

151:                                              ; preds = %145
  %152 = getelementptr inbounds nuw i8, ptr %146, i64 16
  br label %155

153:                                              ; preds = %155, %145
  %154 = icmp eq ptr %146, @maps0
  br i1 %154, label %168, label %165

155:                                              ; preds = %155, %151
  %156 = phi i64 [ 0, %151 ], [ %162, %155 ]
  %157 = getelementptr inbounds nuw [255 x [2 x i64]], ptr %152, i64 0, i64 %156
  %158 = load i64, ptr %157, align 8, !tbaa !2
  %159 = getelementptr inbounds nuw i8, ptr %157, i64 8
  %160 = load i64, ptr %159, align 8, !tbaa !2
  %161 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 11, i64 %158, i64 %160, i64 0, i64 0) #5, !srcloc !8
  %162 = add nuw i64 %156, 1
  %163 = load i64, ptr %148, align 8, !tbaa !30
  %164 = icmp ult i64 %162, %163
  br i1 %164, label %155, label %153, !llvm.loop !45

165:                                              ; preds = %153
  %166 = ptrtoint ptr %146 to i64
  %167 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 11, i64 %166, i64 4096, i64 0, i64 0) #5, !srcloc !8
  br label %168

168:                                              ; preds = %165, %153
  %169 = icmp eq ptr %147, null
  br i1 %169, label %143, label %145, !llvm.loop !46

170:                                              ; preds = %143
  %171 = load i64, ptr @brk_before, align 8, !tbaa !2
  %172 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 12, i64 %171, i64 0, i64 0, i64 0) #5, !srcloc !8
  br label %173

173:                                              ; preds = %170, %143
  %174 = load i64, ptr @dumpable, align 8, !tbaa !2
  %175 = icmp sgt i64 %174, -1
  br i1 %175, label %176, label %178

176:                                              ; preds = %173
  %177 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 157, i64 4, i64 %174, i64 0, i64 0) #5, !srcloc !8
  br label %178

178:                                              ; preds = %176, %173
  %179 = load i64, ptr @thp, align 8, !tbaa !2
  %180 = icmp sgt i64 %179, -1
  br i1 %180, label %181, label %183

181:                                              ; preds = %178
  %182 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 157, i64 41, i64 %179, i64 0, i64 0) #5, !srcloc !8
  br label %183

183:                                              ; preds = %181, %178
  %184 = load i64, ptr @ksm, align 8, !tbaa !2
  %185 = icmp sgt i64 %184, -1
  br i1 %185, label %186, label %188

186:                                              ; preds = %183
  %187 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 157, i64 67, i64 %184, i64 0, i64 0) #5, !srcloc !8
  br label %188

188:                                              ; preds = %186, %183
  %189 = icmp slt i64 %1, 0
  br i1 %189, label %206, label %190

190:                                              ; preds = %188
  %191 = load i1, ptr @redo, align 1
  br i1 %191, label %192, label %206

192:                                              ; preds = %190
  store i1 false, ptr @redo, align 1
  store i8 1, ptr %0, align 1, !tbaa !9
  %193 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 61, i64 range(i64 1, 0) %1, i64 0, i64 0, i64 0) #5, !srcloc !8
  %194 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 57, i64 0, i64 0, i64 0, i64 0) #5, !srcloc !8
  %195 = icmp eq i64 %194, 0
  br i1 %195, label %196, label %206

196:                                              ; preds = %192
  call void @llvm.lifetime.start.p0(i64 8, ptr nonnull %3) #5
  store i64 65536, ptr %3, align 8, !tbaa !2
  %197 = load i32, ptr @held, align 4, !tbaa !6
  %198 = icmp eq i32 %197, 0
  %199 = load i8, ptr @view, align 1
  %200 = icmp ne i8 %199, 0
  %201 = select i1 %198, i1 true, i1 %200
  br i1 %201, label %205, label %202

202:                                              ; preds = %196
  %203 = ptrtoint ptr %3 to i64
  %204 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 14, i64 1, i64 %203, i64 0, i64 8) #5, !srcloc !8
  br label %205

205:                                              ; preds = %202, %196
  call void @llvm.lifetime.end.p0(i64 8, ptr nonnull %3) #5
  br label %206

206:                                              ; preds = %205, %192, %190, %188, %21, %9, %8
  %207 = phi i64 [ 0, %8 ], [ 0, %9 ], [ %1, %21 ], [ %1, %188 ], [ 0, %205 ], [ %194, %192 ], [ %1, %190 ]
  ret i64 %207
}

; Function Attrs: nocallback nofree nosync nounwind speculatable willreturn memory(none)
declare i64 @llvm.umax.i64(i64, i64) #4

; Function Attrs: nocallback nofree nosync nounwind speculatable willreturn memory(none)
declare { i64, i1 } @llvm.umul.with.overflow.i64(i64, i64) #4

attributes #0 = { nounwind "min-legal-vector-width"="0" "no-builtins" "no-trapping-math"="true" "stack-protector-buffer-size"="8" "target-cpu"="x86-64" "target-features"="+cmov,+cx8,+fxsr,+mmx,+sse,+sse2,+x87" "tune-cpu"="generic" }
attributes #1 = { mustprogress nocallback nofree nosync nounwind willreturn memory(argmem: readwrite) }
attributes #2 = { noreturn nounwind "min-legal-vector-width"="0" "no-builtins" "no-trapping-math"="true" "stack-protector-buffer-size"="8" "target-cpu"="x86-64" "target-features"="+cmov,+cx8,+fxsr,+mmx,+sse,+sse2,+x87" "tune-cpu"="generic" }
attributes #3 = { mustprogress nocallback nofree nounwind willreturn memory(argmem: write) }
attributes #4 = { nocallback nofree nosync nounwind speculatable willreturn memory(none) }
attributes #5 = { nounwind }
attributes #6 = { nobuiltin "no-builtins" }
attributes #7 = { nobuiltin nounwind "no-builtins" }

!llvm.module.flags = !{!0}
!llvm.ident = !{!1}

!0 = !{i32 1, !"wchar_size", i32 4}
!1 = !{!"clang version 21.1.7"}
!2 = !{!3, !3, i64 0}
!3 = !{!"long", !4, i64 0}
!4 = !{!"omnipotent char", !5, i64 0}
!5 = !{!"Simple C/C++ TBAA"}
!6 = !{!7, !7, i64 0}
!7 = !{!"int", !4, i64 0}
!8 = !{i64 1044}
!9 = !{!4, !4, i64 0}
!10 = !{!11, !11, i64 0}
!11 = !{!"p1 _ZTS5chunk", !12, i64 0}
!12 = !{!"any pointer", !4, i64 0}
!13 = !{!14, !3, i64 16}
!14 = !{!"chunk", !11, i64 0, !3, i64 8, !3, i64 16}
!15 = !{!14, !3, i64 8}
!16 = !{i64 6160}
!17 = !{!14, !11, i64 0}
!18 = distinct !{!18, !19}
!19 = !{!"llvm.loop.unroll.disable"}
!20 = distinct !{!20, !21, !22, !23}
!21 = !{!"llvm.loop.mustprogress"}
!22 = !{!"llvm.loop.isvectorized", i32 1}
!23 = !{!"llvm.loop.unroll.runtime.disable"}
!24 = distinct !{!24, !21, !22, !23}
!25 = distinct !{!25, !21, !22}
!26 = !{!27, !27, i64 0}
!27 = !{!"p1 omnipotent char", !12, i64 0}
!28 = !{!29, !29, i64 0}
!29 = !{!"p1 _ZTS4maps", !12, i64 0}
!30 = !{!31, !3, i64 8}
!31 = !{!"maps", !29, i64 0, !3, i64 8, !4, i64 16}
!32 = !{!31, !29, i64 0}
!33 = distinct !{!33, !21}
!34 = !{!12, !12, i64 0}
!35 = !{!36, !11, i64 0}
!36 = !{!"", !14, i64 0, !4, i64 24}
!37 = !{!36, !3, i64 8}
!38 = !{!36, !3, i64 16}
!39 = distinct !{!39, !19}
!40 = distinct !{!40, !21, !22, !23}
!41 = distinct !{!41, !21, !22, !23}
!42 = distinct !{!42, !21}
!43 = distinct !{!43, !21, !22}
!44 = distinct !{!44, !21}
!45 = distinct !{!45, !21}
!46 = distinct !{!46, !21}
